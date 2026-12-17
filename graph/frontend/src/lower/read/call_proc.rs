//! Procedure call lowering (`CALL proc(...) [YIELD ...] [WHERE ...]`).
//!
//! Resolves procedures in order:
//! 1. Session-registered table procedures (`ProcedureSpec`, e.g. TCK `test.*`).
//! 2. Built-in graph introspection and FTS procedures (`db.labels`,
//!    `db.relationshipTypes`, `db.propertyKeys`, `db.schema`,
//!    `db.index.fulltext.queryNodes`).
//! 3. Built-in scalar functions called via `CALL fn(args)` (Apache AGE style).

use std::collections::HashSet;

use turso_ast as ast;
use turso_graph_cypher::{CallClause, Expression};

use crate::error::{Error, Result, STATUS_SYNTAX_ERROR};
use crate::lower::ast_builder::{
    and_all, bin, fn_call, is_null, lit_bool, lit_int, lit_null, lit_real, lit_text, name,
    one_select, or_all, param_named, qual, result_col, select_from_one, table_call, table_ref,
};
use crate::lower::expr::{lower_expr, lower_function, VarBinding};
use crate::lower::{ProcedureSpec, ProcedureValue};
use crate::schema_state::SourceKind;

use super::{ExportedKind, LoweredBranch, StageBuilder};

enum ProcColKind {
    Scalar,
    OwnedNode,
}

struct ResolvedProcedure {
    select: ast::Select,
    outputs: Vec<(String, ProcColKind)>,
}

impl<'a> StageBuilder<'a> {
    /// Lowers a `CALL proc(...) [YIELD ...] [WHERE ...]` clause.
    ///
    /// When `is_final` is true (no trailing `RETURN`), returns `Some(LoweredBranch)`
    /// projecting the yielded or default output columns directly. Otherwise
    /// binds the yielded columns into `self.scope.vars` and returns `None`.
    pub(super) fn lower_call_procedure(
        &mut self,
        clause: &CallClause,
        is_standalone: bool,
        is_final: bool,
        export_entities: bool,
    ) -> Result<Option<LoweredBranch>> {
        let proc_name = &clause.name.value;
        if let Some(spec) = self
            .scope
            .options
            .procedures
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(proc_name))
            .cloned()
        {
            return self.lower_registered_procedure(
                clause,
                &spec,
                is_standalone,
                is_final,
                export_entities,
            );
        }

        let resolved = self.resolve_builtin_procedure(clause)?;
        self.apply_resolved_procedure(clause, resolved, is_standalone, is_final, export_entities)
    }

    fn lower_registered_procedure(
        &mut self,
        clause: &CallClause,
        spec: &ProcedureSpec,
        is_standalone: bool,
        is_final: bool,
        export_entities: bool,
    ) -> Result<Option<LoweredBranch>> {
        if !clause.explicit_args && !is_standalone {
            return Err(Error::cypher(
                STATUS_SYNTAX_ERROR,
                "InvalidArgumentPassingMode: in-query CALL requires explicit argument list",
            ));
        }

        let arg_exprs: Vec<Box<ast::Expr>> = if clause.explicit_args {
            if clause.arguments.len() != spec.inputs.len() {
                return Err(Error::cypher(
                    STATUS_SYNTAX_ERROR,
                    format!(
                        "InvalidNumberOfArguments: procedure `{}` expects {} argument(s), got {}",
                        spec.name,
                        spec.inputs.len(),
                        clause.arguments.len()
                    ),
                ));
            }
            clause
                .arguments
                .iter()
                .map(|a| lower_expr(&a.value, &mut self.scope))
                .collect::<Result<Vec<_>>>()?
        } else {
            spec.inputs
                .iter()
                .map(|param_name| {
                    let idx = self.scope.param_index(param_name);
                    param_named(idx, param_name)
                })
                .collect()
        };

        // Void procedure (`outputs.is_empty()`): cannot YIELD anything.
        if spec.outputs.is_empty() {
            if clause.yield_all || !clause.yields.is_empty() {
                return Err(Error::cypher(
                    STATUS_SYNTAX_ERROR,
                    format!(
                        "InvalidCall: procedure `{}` has no output columns to YIELD",
                        spec.name
                    ),
                ));
            }
            if is_final {
                let empty = select_from_one(
                    None,
                    one_select(
                        false,
                        vec![result_col(lit_int(1), Some("_void"))],
                        None,
                        Some(lit_int(0)),
                        None,
                    ),
                    Vec::new(),
                    None,
                );
                return Ok(Some((empty, Vec::new(), Vec::new())));
            }
            return Ok(None);
        }

        let in_count = spec.inputs.len();
        let total_cols = in_count + spec.outputs.len();
        let mut row_selects = Vec::with_capacity(spec.rows.len());
        for row in &spec.rows {
            if row.len() < total_cols {
                continue;
            }
            let mut cols = Vec::with_capacity(total_cols);
            for (idx, val) in row.iter().take(in_count).enumerate() {
                cols.push(result_col(proc_val_to_ast(val), Some(&format!("_in{idx}"))));
            }
            for (out_name, val) in spec.outputs.iter().zip(row.iter().skip(in_count)) {
                cols.push(result_col(proc_val_to_ast(val), Some(out_name)));
            }
            row_selects.push(one_select(false, cols, None, None, None));
        }

        let proc_sel = if row_selects.is_empty() {
            let cols = spec
                .outputs
                .iter()
                .map(|out_name| result_col(lit_null(), Some(out_name)))
                .collect();
            select_from_one(
                None,
                one_select(false, cols, None, Some(lit_int(0)), None),
                Vec::new(),
                None,
            )
        } else {
            let mut iter = row_selects.into_iter();
            let first = iter.next().expect("non-empty rows");
            let compounds = iter
                .map(|sel| ast::CompoundSelect {
                    operator: ast::CompoundOperator::UnionAll,
                    select: sel,
                })
                .collect();
            let raw_union = ast::Select {
                with: None,
                body: ast::SelectBody {
                    select: first,
                    compounds,
                },
                order_by: Vec::new(),
                limit: None,
            };
            let mut filters = Vec::with_capacity(in_count);
            for (idx, arg_expr) in arg_exprs.into_iter().enumerate() {
                let col_expr = qual("_pr", format!("_in{idx}"));
                let eq = bin(col_expr.clone(), ast::Operator::Equals, arg_expr.clone());
                let both_null =
                    and_all(vec![is_null(col_expr), is_null(arg_expr)]).expect("two items");
                filters.push(or_all(vec![eq, both_null]).expect("two items"));
            }
            let out_cols = spec
                .outputs
                .iter()
                .map(|out_name| result_col(qual("_pr", out_name), Some(out_name)))
                .collect();
            select_from_one(
                None,
                one_select(
                    false,
                    out_cols,
                    Some(ast::FromClause {
                        select: Box::new(ast::SelectTable::Select {
                            select: raw_union,
                            alias: Some(ast::As::As(name("_pr"))),
                            lateral: false,
                        }),
                        joins: Vec::new(),
                    }),
                    and_all(filters),
                    None,
                ),
                Vec::new(),
                None,
            )
        };

        let outputs = spec
            .outputs
            .iter()
            .map(|o| (o.clone(), ProcColKind::Scalar))
            .collect();
        self.apply_resolved_procedure(
            clause,
            ResolvedProcedure {
                select: proc_sel,
                outputs,
            },
            is_standalone,
            is_final,
            export_entities,
        )
    }

    fn resolve_builtin_procedure(&mut self, clause: &CallClause) -> Result<ResolvedProcedure> {
        let lc = clause.name.value.to_ascii_lowercase();
        match lc.as_str() {
            "db.labels" | "test.labels" => {
                if !clause.arguments.is_empty() {
                    return Err(Error::cypher(
                        STATUS_SYNTAX_ERROR,
                        format!("procedure `{}` takes 0 arguments", clause.name.value),
                    ));
                }
                let select = if self.graph.owned {
                    let lbl_tbl = self.graph.owned_labels_table();
                    select_from_one(
                        None,
                        one_select(
                            true,
                            vec![result_col(qual("_l", "label"), Some("label"))],
                            Some(ast::FromClause {
                                select: table_ref(&lbl_tbl, Some("_l")),
                                joins: Vec::new(),
                            }),
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    )
                } else {
                    let labels: Vec<&str> = self
                        .graph
                        .sources
                        .iter()
                        .filter(|s| s.kind == SourceKind::Node)
                        .map(|s| s.name.as_str())
                        .collect();
                    static_string_list_select("label", &labels)
                };
                Ok(ResolvedProcedure {
                    select,
                    outputs: vec![("label".to_owned(), ProcColKind::Scalar)],
                })
            }
            "db.relationshiptypes" => {
                if !clause.arguments.is_empty() {
                    return Err(Error::cypher(
                        STATUS_SYNTAX_ERROR,
                        format!("procedure `{}` takes 0 arguments", clause.name.value),
                    ));
                }
                let select = if self.graph.owned {
                    let edge_tbl = self.graph.owned_edges_table();
                    select_from_one(
                        None,
                        one_select(
                            true,
                            vec![result_col(qual("_e", "type"), Some("relationshipType"))],
                            Some(ast::FromClause {
                                select: table_ref(&edge_tbl, Some("_e")),
                                joins: Vec::new(),
                            }),
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    )
                } else {
                    let types: Vec<&str> = self
                        .graph
                        .sources
                        .iter()
                        .filter(|s| s.kind == SourceKind::Relationship)
                        .map(|s| s.name.as_str())
                        .collect();
                    static_string_list_select("relationshipType", &types)
                };
                Ok(ResolvedProcedure {
                    select,
                    outputs: vec![("relationshipType".to_owned(), ProcColKind::Scalar)],
                })
            }
            "db.propertykeys" => {
                if !clause.arguments.is_empty() {
                    return Err(Error::cypher(
                        STATUS_SYNTAX_ERROR,
                        format!("procedure `{}` takes 0 arguments", clause.name.value),
                    ));
                }
                let select = if self.graph.owned {
                    let n_tbl = self.graph.owned_nodes_table();
                    let e_tbl = self.graph.owned_edges_table();
                    let n_sel = one_select(
                        false,
                        vec![result_col(qual("_n", "props"), Some("props"))],
                        Some(ast::FromClause {
                            select: table_ref(&n_tbl, Some("_n")),
                            joins: Vec::new(),
                        }),
                        None,
                        None,
                    );
                    let e_sel = one_select(
                        false,
                        vec![result_col(qual("_e", "props"), Some("props"))],
                        Some(ast::FromClause {
                            select: table_ref(&e_tbl, Some("_e")),
                            joins: Vec::new(),
                        }),
                        None,
                        None,
                    );
                    let union_props = ast::Select {
                        with: None,
                        body: ast::SelectBody {
                            select: n_sel,
                            compounds: vec![ast::CompoundSelect {
                                operator: ast::CompoundOperator::UnionAll,
                                select: e_sel,
                            }],
                        },
                        order_by: Vec::new(),
                        limit: None,
                    };
                    select_from_one(
                        None,
                        one_select(
                            true,
                            vec![result_col(qual("_j", "key"), Some("propertyKey"))],
                            Some(ast::FromClause {
                                select: Box::new(ast::SelectTable::Select {
                                    select: union_props,
                                    alias: Some(ast::As::As(name("_p"))),
                                    lateral: false,
                                }),
                                joins: vec![crate::lower::ast_builder::join_cross(table_call(
                                    "json_each",
                                    vec![fn_call("json", vec![qual("_p", "props")])],
                                    Some("_j"),
                                ))],
                            }),
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    )
                } else {
                    static_string_list_select("propertyKey", &[])
                };
                Ok(ResolvedProcedure {
                    select,
                    outputs: vec![("propertyKey".to_owned(), ProcColKind::Scalar)],
                })
            }
            "db.schema" | "db.schema.visualization" => {
                let select = if self.graph.owned {
                    let lbl_tbl = self.graph.owned_labels_table();
                    let edge_tbl = self.graph.owned_edges_table();
                    let lbl_sub = crate::lower::ast_builder::subquery(select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(
                                fn_call("json_group_array", vec![qual("_l", "label")]),
                                None,
                            )],
                            Some(ast::FromClause {
                                select: Box::new(ast::SelectTable::Select {
                                    select: select_from_one(
                                        None,
                                        one_select(
                                            true,
                                            vec![result_col(qual("_l0", "label"), Some("label"))],
                                            Some(ast::FromClause {
                                                select: table_ref(&lbl_tbl, Some("_l0")),
                                                joins: Vec::new(),
                                            }),
                                            None,
                                            None,
                                        ),
                                        Vec::new(),
                                        None,
                                    ),
                                    alias: Some(ast::As::As(name("_l"))),
                                    lateral: false,
                                }),
                                joins: Vec::new(),
                            }),
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    ));
                    let rel_sub = crate::lower::ast_builder::subquery(select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(
                                fn_call("json_group_array", vec![qual("_e", "type")]),
                                None,
                            )],
                            Some(ast::FromClause {
                                select: Box::new(ast::SelectTable::Select {
                                    select: select_from_one(
                                        None,
                                        one_select(
                                            true,
                                            vec![result_col(qual("_e0", "type"), Some("type"))],
                                            Some(ast::FromClause {
                                                select: table_ref(&edge_tbl, Some("_e0")),
                                                joins: Vec::new(),
                                            }),
                                            None,
                                            None,
                                        ),
                                        Vec::new(),
                                        None,
                                    ),
                                    alias: Some(ast::As::As(name("_e"))),
                                    lateral: false,
                                }),
                                joins: Vec::new(),
                            }),
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    ));
                    select_from_one(
                        None,
                        one_select(
                            false,
                            vec![
                                result_col(lbl_sub, Some("nodes")),
                                result_col(rel_sub, Some("relationships")),
                            ],
                            None,
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    )
                } else {
                    select_from_one(
                        None,
                        one_select(
                            false,
                            vec![
                                result_col(lit_text("[]"), Some("nodes")),
                                result_col(lit_text("[]"), Some("relationships")),
                            ],
                            None,
                            None,
                            None,
                        ),
                        Vec::new(),
                        None,
                    )
                };
                Ok(ResolvedProcedure {
                    select,
                    outputs: vec![
                        ("nodes".to_owned(), ProcColKind::Scalar),
                        ("relationships".to_owned(), ProcColKind::Scalar),
                    ],
                })
            }
            "db.index.fulltext.querynodes" => self.resolve_fts_query_nodes(clause),
            _ => self.resolve_scalar_function_procedure(clause),
        }
    }

    fn resolve_fts_query_nodes(&mut self, clause: &CallClause) -> Result<ResolvedProcedure> {
        if clause.arguments.len() != 2 {
            return Err(Error::cypher(
                STATUS_SYNTAX_ERROR,
                "db.index.fulltext.queryNodes requires (indexName, queryString)",
            ));
        }
        let index_name = match &clause.arguments[0].value {
            Expression::Literal(turso_graph_cypher::Literal::Text(s)) => s.clone(),
            _ => String::new(),
        };
        let fts_spec = self.graph.extensions.iter().find_map(|ext| {
            if ext.kind == "fts" && ext.name == index_name {
                serde_json::from_slice::<crate::fts::RegisteredFtsIndex>(&ext.body)
                    .ok()
                    .map(|reg| reg.spec)
            } else {
                None
            }
        });
        let Some(spec) = fts_spec else {
            let empty = select_from_one(
                None,
                one_select(
                    false,
                    vec![
                        result_col(lit_null(), Some("node")),
                        result_col(lit_null(), Some("node__labels")),
                        result_col(lit_null(), Some("node__props")),
                        result_col(lit_null(), Some("score")),
                    ],
                    None,
                    Some(lit_int(0)),
                    None,
                ),
                Vec::new(),
                None,
            );
            return Ok(ResolvedProcedure {
                select: empty,
                outputs: vec![
                    ("node".to_owned(), ProcColKind::OwnedNode),
                    ("score".to_owned(), ProcColKind::Scalar),
                ],
            });
        };

        let query_expr = lower_expr(&clause.arguments[1].value, &mut self.scope)?;
        let nodes_tbl = self.graph.owned_nodes_table();
        let labels_tbl = self.graph.owned_labels_table();
        let mut conds = Vec::new();
        if let Some(lbl) = &spec.label {
            conds.push(super::owned_label_exists(
                &labels_tbl,
                "_fn",
                "id",
                lbl,
                "_fl",
            ));
        }
        let mut prop_matches = Vec::new();
        for prop in &spec.columns {
            let extracted = if prop == "props" {
                fn_call("json", vec![qual("_fn", "props")])
            } else {
                fn_call(
                    "json_extract",
                    vec![
                        qual("_fn", "props"),
                        crate::lower::ast_builder::json_path_literal(prop),
                    ],
                )
            };
            let pattern = bin(
                bin(lit_text("%"), ast::Operator::Concat, query_expr.clone()),
                ast::Operator::Concat,
                lit_text("%"),
            );
            prop_matches.push(Box::new(ast::Expr::Like {
                lhs: fn_call("lower", vec![extracted]),
                not: false,
                op: ast::LikeOperator::Like,
                rhs: fn_call("lower", vec![pattern]),
                escape: None,
            }));
        }
        if let Some(any_match) = or_all(prop_matches) {
            conds.push(any_match);
        }
        let select = select_from_one(
            None,
            one_select(
                false,
                vec![
                    result_col(qual("_fn", "id"), Some("node")),
                    result_col(qual("_fn", "labels"), Some("node__labels")),
                    result_col(qual("_fn", "props"), Some("node__props")),
                    result_col(lit_real(1.0), Some("score")),
                ],
                Some(ast::FromClause {
                    select: table_ref(&nodes_tbl, Some("_fn")),
                    joins: Vec::new(),
                }),
                and_all(conds),
                None,
            ),
            Vec::new(),
            None,
        );
        Ok(ResolvedProcedure {
            select,
            outputs: vec![
                ("node".to_owned(), ProcColKind::OwnedNode),
                ("score".to_owned(), ProcColKind::Scalar),
            ],
        })
    }

    fn resolve_scalar_function_procedure(
        &mut self,
        clause: &CallClause,
    ) -> Result<ResolvedProcedure> {
        let short_name = clause
            .name
            .value
            .rsplit('.')
            .next()
            .unwrap_or(&clause.name.value);
        let lc = short_name.to_ascii_lowercase();
        let is_known_scalar = matches!(
            lc.as_str(),
            "sqrt"
                | "abs"
                | "ceil"
                | "floor"
                | "round"
                | "sin"
                | "cos"
                | "tan"
                | "asin"
                | "acos"
                | "atan"
                | "atan2"
                | "exp"
                | "log"
                | "log10"
                | "sign"
                | "pi"
                | "e"
                | "rand"
                | "lower"
                | "tolower"
                | "upper"
                | "toupper"
                | "trim"
                | "btrim"
                | "ltrim"
                | "rtrim"
                | "reverse"
                | "size"
                | "length"
                | "tointeger"
                | "tofloat"
                | "tostring"
                | "toboolean"
                | "coalesce"
                | "range"
                | "split"
                | "replace"
                | "substring"
                | "left"
                | "right"
                | "head"
                | "tail"
                | "last"
                | "keys"
                | "labels"
                | "type"
                | "id"
                | "properties"
                | "nodes"
                | "relationships"
        );
        if !is_known_scalar {
            return Err(Error::cypher(
                STATUS_SYNTAX_ERROR,
                format!(
                    "ProcedureNotFound: unknown procedure `{}`",
                    clause.name.value
                ),
            ));
        }
        let expr = lower_function(short_name, &clause.arguments, false, false, &mut self.scope)?;
        let select = select_from_one(
            None,
            one_select(
                false,
                vec![result_col(expr, Some(short_name))],
                None,
                None,
                None,
            ),
            Vec::new(),
            None,
        );
        Ok(ResolvedProcedure {
            select,
            outputs: vec![(short_name.to_owned(), ProcColKind::Scalar)],
        })
    }

    fn apply_resolved_procedure(
        &mut self,
        clause: &CallClause,
        resolved: ResolvedProcedure,
        is_standalone: bool,
        is_final: bool,
        export_entities: bool,
    ) -> Result<Option<LoweredBranch>> {
        if !is_standalone && !clause.yield_all && clause.yields.is_empty() {
            return Err(Error::cypher(
                STATUS_SYNTAX_ERROR,
                "InvalidCall: procedure call inside a query requires explicit YIELD",
            ));
        }

        let selected: Vec<(String, String, &ProcColKind)> =
            if clause.yield_all || clause.yields.is_empty() {
                resolved
                    .outputs
                    .iter()
                    .map(|(col, kind)| (col.clone(), col.clone(), kind))
                    .collect()
            } else {
                let mut seen_aliases = HashSet::new();
                let mut list = Vec::with_capacity(clause.yields.len());
                for y in &clause.yields {
                    let Some((_, kind)) = resolved.outputs.iter().find(|(c, _)| c == &y.name.value)
                    else {
                        return Err(Error::cypher(
                            STATUS_SYNTAX_ERROR,
                            format!(
                                "UnknownProcedureOutput: procedure `{}` does not yield `{}`",
                                clause.name.value, y.name.value
                            ),
                        ));
                    };
                    let exposed = y
                        .alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| y.name.value.clone());
                    if !seen_aliases.insert(exposed.clone()) {
                        return Err(Error::cypher(
                            STATUS_SYNTAX_ERROR,
                            format!("VariableAlreadyBound: duplicate YIELD column `{exposed}`"),
                        ));
                    }
                    list.push((y.name.value.clone(), exposed, kind));
                }
                list
            };

        let proc_alias = self.fresh_alias("proc");
        let proc_tbl = Box::new(ast::SelectTable::Select {
            select: resolved.select,
            alias: Some(ast::As::As(name(&proc_alias))),
            lateral: false,
        });
        self.push_table(proc_tbl, false, None);

        let labels_table = self.graph.owned_labels_table();
        let mut bound_exports: Vec<(String, ExportedKind)> = Vec::with_capacity(selected.len());
        let mut col_types = Vec::with_capacity(selected.len());
        for (src_col, exposed_name, kind) in &selected {
            match kind {
                ProcColKind::OwnedNode => {
                    let labels_col = format!("{src_col}__labels");
                    let props_col = format!("{src_col}__props");
                    self.scope.vars.insert(
                        exposed_name.clone(),
                        VarBinding::OwnedNode {
                            alias: proc_alias.clone(),
                            id_col: src_col.clone(),
                            labels_col: labels_col.clone(),
                            props_col: props_col.clone(),
                            labels_table: labels_table.clone(),
                        },
                    );
                    bound_exports.push((
                        exposed_name.clone(),
                        ExportedKind::OwnedNode {
                            labels_col,
                            props_col,
                            labels_table: labels_table.clone(),
                        },
                    ));
                    col_types.push(turso_graph_ir::ValueType::Node);
                }
                ProcColKind::Scalar => {
                    self.scope.vars.insert(
                        exposed_name.clone(),
                        VarBinding::Scalar {
                            expr: qual(&proc_alias, src_col),
                        },
                    );
                    bound_exports.push((exposed_name.clone(), ExportedKind::Scalar));
                    col_types.push(turso_graph_ir::ValueType::Any);
                }
            }
        }

        if let Some(pred) = &clause.predicate {
            let cond = lower_expr(&pred.value, &mut self.scope)?;
            self.predicates.push(cond);
        }

        if !is_final {
            return Ok(None);
        }

        let mut cols = Vec::with_capacity(selected.len());
        for (src_col, exposed_name, kind) in &selected {
            cols.push(result_col(qual(&proc_alias, src_col), Some(exposed_name)));
            if export_entities && matches!(kind, ProcColKind::OwnedNode) {
                cols.push(result_col(
                    qual(&proc_alias, format!("{src_col}__labels")),
                    Some(&format!("{exposed_name}__labels")),
                ));
                cols.push(result_col(
                    qual(&proc_alias, format!("{src_col}__props")),
                    Some(&format!("{exposed_name}__props")),
                ));
            }
        }
        let from = self.base.take().map(|select| ast::FromClause {
            select,
            joins: std::mem::take(&mut self.joins),
        });
        let where_clause = and_all(std::mem::take(&mut self.predicates));
        let sel = select_from_one(
            None,
            one_select(false, cols, from, where_clause, None),
            Vec::new(),
            None,
        );
        Ok(Some((sel, col_types, bound_exports)))
    }
}

fn proc_val_to_ast(val: &ProcedureValue) -> Box<ast::Expr> {
    match val {
        ProcedureValue::Null => lit_null(),
        ProcedureValue::Bool(b) => lit_bool(*b),
        ProcedureValue::Int(i) => lit_int(*i),
        ProcedureValue::Float(f) => lit_real(*f),
        ProcedureValue::Text(s) => lit_text(s),
    }
}

fn static_string_list_select(col_name: &str, items: &[&str]) -> ast::Select {
    if items.is_empty() {
        return select_from_one(
            None,
            one_select(
                false,
                vec![result_col(lit_null(), Some(col_name))],
                None,
                Some(lit_int(0)),
                None,
            ),
            Vec::new(),
            None,
        );
    }
    let mut iter = items.iter().map(|s| {
        one_select(
            false,
            vec![result_col(lit_text(s), Some(col_name))],
            None,
            None,
            None,
        )
    });
    let first = iter.next().expect("non-empty");
    let compounds = iter
        .map(|select| ast::CompoundSelect {
            operator: ast::CompoundOperator::UnionAll,
            select,
        })
        .collect();
    ast::Select {
        with: None,
        body: ast::SelectBody {
            select: first,
            compounds,
        },
        order_by: Vec::new(),
        limit: None,
    }
}
