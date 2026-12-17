//! Variable-length path (`[*min..max]`) recursive CTE and CSR `graph_expand` lowering.

use turso_ast as ast;
use turso_graph_cypher::{
    Direction, NodePattern, PathPattern, RelationshipPattern, ShortestPathKind,
};

use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, cte, fn_call, is_null, join_inner, lit_int, lit_null, lit_text, one_select,
    or_all, qual, result_col, table_call, table_ref,
};
use crate::lower::expr::VarBinding;
use crate::schema_init::{owned_edges_table, owned_nodes_table};
use crate::snapshot::{DEFAULT_END_ROLE_ID, DEFAULT_START_ROLE_ID};
use crate::vtab::GRAPH_EXPAND_VTAB_NAME;

use super::{extract_binary_role_cols, resolve_adopted_rel_source, BoundNode, StageBuilder};

impl<'a> StageBuilder<'a> {
    /// rowid-queued `WITH RECURSIVE` CTE over covering edge indexes (or adopted
    /// FK edge tables), with trail edge-uniqueness cycle prevention and 0-hop
    /// support.
    pub(super) fn lower_var_length_step(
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

    /// Lowers `MATCH [p =] shortestPath((a)-[r:T*min..max]->(b))` and
    /// `allShortestPaths(...)` directly onto the CSR-backed `graph_expand` TVF.
    pub(super) fn lower_shortest_path_pattern(
        &mut self,
        path: &PathPattern,
        kind: ShortestPathKind,
        optional: bool,
    ) -> Result<()> {
        let Some((rel, end_pat)) = path.steps.first() else {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                "shortestPath pattern requires a relationship",
            ));
        };
        let start_node = self.bind_node(&path.start, optional)?;
        let end_node = self.bind_node(end_pat, optional)?;

        let (from_role, to_role, symmetric) = match rel.direction {
            Direction::Outgoing => (DEFAULT_START_ROLE_ID, DEFAULT_END_ROLE_ID, 0_i64),
            Direction::Incoming => (DEFAULT_END_ROLE_ID, DEFAULT_START_ROLE_ID, 0_i64),
            Direction::Both => (DEFAULT_START_ROLE_ID, DEFAULT_END_ROLE_ID, 1_i64),
        };
        let (min_hops, max_hops) = match &rel.range {
            Some(r) => (
                i64::from(r.value.min.unwrap_or(1)),
                i64::from(r.value.max.unwrap_or(64)),
            ),
            None => (1_i64, 1_i64),
        };
        let rel_type_expr = if rel.types.is_empty() {
            lit_null()
        } else if rel.types.len() == 1 {
            lit_text(&rel.types[0].value)
        } else {
            let names: Vec<&str> = rel.types.iter().map(|t| t.value.as_str()).collect();
            lit_text(&serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned()))
        };
        let mode = match kind {
            ShortestPathKind::Single => 1_i64,
            ShortestPathKind::All => 2_i64,
        };
        let graph_id = self.graph.id.get() as i64;
        let ge_alias = self.fresh_alias("sp");
        let ge_tbl = table_call(
            GRAPH_EXPAND_VTAB_NAME,
            vec![
                lit_int(graph_id),
                qual(&start_node.alias, &start_node.id_col),
                rel_type_expr,
                lit_int(i64::from(from_role)),
                lit_int(i64::from(to_role)),
                lit_int(symmetric),
                lit_int(min_hops),
                lit_int(max_hops),
                qual(&end_node.alias, &end_node.id_col),
                lit_int(mode),
            ],
            Some(&ge_alias),
        );
        self.push_table(ge_tbl, optional, None);

        if let Some(rel_var) = &rel.variable {
            self.scope.vars.insert(
                rel_var.value.clone(),
                VarBinding::Scalar {
                    expr: qual(&ge_alias, "path_rels"),
                },
            );
        }
        if let Some(pvar) = &path.variable {
            self.scope.vars.insert(
                pvar.value.clone(),
                VarBinding::Path {
                    nodes_expr: qual(&ge_alias, "path_nodes"),
                    rels_expr: qual(&ge_alias, "path_rels"),
                    hops_expr: qual(&ge_alias, "hops"),
                    null_guard: Some(is_null(qual(&ge_alias, "end_node"))),
                },
            );
        }
        Ok(())
    }
}
