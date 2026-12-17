//! `UNWIND`, `CALL { ... }` subquery, `WITH` CTE chaining, `RETURN`, and aggregate lifting.

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{Expression, ProjectionClause, ProjectionItem, Query, Spanned};

use crate::error::Result;
use crate::lower::ast_builder::{
    and_all, cte, fn_call, lateral_subquery, lit_int, lit_null, name, one_select, qual, result_col,
    select_from_one, sorted_col, table_call, table_ref,
};
use crate::lower::expr::{contains_aggregate, infer_expr_type, lower_expr, VarBinding};

use super::{lower_branch_with_vars, ExportedKind, LoweredBranch, StageBuilder};

impl<'a> StageBuilder<'a> {
    pub(super) fn lower_unwind(&mut self, expr: &Expression, alias: &str) -> Result<()> {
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

    pub(super) fn lower_call_subquery(&mut self, sub_query: &Query) -> Result<()> {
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
            self.scope.options.clone(),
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
                self.scope.options.clone(),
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
                self.scope.options.clone(),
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
                    self.scope.options.clone(),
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
                    labels_table,
                } => VarBinding::OwnedNode {
                    alias: sub_alias.clone(),
                    id_col: var_name.clone(),
                    labels_col,
                    props_col,
                    labels_table,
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
    pub(super) fn lower_with(&mut self, with_proj: &ProjectionClause) -> Result<()> {
        let mut columns = Vec::new();
        let mut col_names = Vec::new();
        let mut has_agg = false;
        let mut non_agg_exprs = Vec::new();
        let mut alias_map: HashMap<String, Box<ast::Expr>> = HashMap::new();
        let mut exported: Vec<(String, ExportedKind)> = Vec::new();
        let mut seen_aliases = std::collections::HashSet::new();

        validate_projection_aggregates(&with_proj.items)?;

        for (idx, item) in with_proj.items.iter().enumerate() {
            match item {
                ProjectionItem::All(_) => {
                    let mut names = self.scope.vars.keys().cloned().collect::<Vec<_>>();
                    names.sort();
                    for var_name in names {
                        seen_aliases.insert(var_name.clone());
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
                    if alias.is_none() && !matches!(expression.value, Expression::Variable(_)) {
                        return Err(crate::error::Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            "NoExpressionAlias: expression in WITH must be aliased (use AS)",
                        ));
                    }
                    let col_alias = projection_alias(expression, alias.as_ref(), idx);
                    if !seen_aliases.insert(col_alias.clone()) {
                        return Err(crate::error::Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            format!("ColumnNameConflict: duplicate alias `{col_alias}` in WITH"),
                        ));
                    }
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
                    if let Expression::Function {
                        name: fn_name,
                        arguments,
                        ..
                    } = &expression.value
                    {
                        if fn_name.value.eq_ignore_ascii_case("coalesce")
                            && !arguments.is_empty()
                            && self.try_export_coalesced_owned_node(
                                arguments,
                                &col_alias,
                                &mut columns,
                                &mut col_names,
                                &mut non_agg_exprs,
                                &mut alias_map,
                                &mut exported,
                            )
                        {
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
        let next_alias = self.fresh_alias("ws");
        let next_base = if self.inline_with {
            Box::new(ast::SelectTable::Select {
                select: cte_select,
                alias: Some(ast::As::As(name(&next_alias))),
                lateral: false,
            })
        } else {
            let cte_name = self.fresh_alias("w");
            let col_refs = col_names.iter().map(String::as_str).collect::<Vec<_>>();
            self.ctes.push(cte(&cte_name, &col_refs, cte_select));
            table_ref(&cte_name, Some(&next_alias))
        };

        self.scope.vars.clear();
        for (var_name, kind) in exported {
            let binding = match kind {
                ExportedKind::Scalar => VarBinding::Scalar {
                    expr: qual(&next_alias, &var_name),
                },
                ExportedKind::OwnedNode {
                    labels_col,
                    props_col,
                    labels_table,
                } => VarBinding::OwnedNode {
                    alias: next_alias.clone(),
                    id_col: var_name.clone(),
                    labels_col,
                    props_col,
                    labels_table,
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
        self.base = Some(next_base);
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
    fn try_export_coalesced_owned_node(
        &self,
        arguments: &[Spanned<Expression>],
        col_alias: &str,
        columns: &mut Vec<ast::ResultColumn>,
        col_names: &mut Vec<String>,
        non_agg_exprs: &mut Vec<Box<ast::Expr>>,
        alias_map: &mut HashMap<String, Box<ast::Expr>>,
        exported: &mut Vec<(String, ExportedKind)>,
    ) -> bool {
        let mut id_args = Vec::with_capacity(arguments.len());
        let mut labels_args = Vec::with_capacity(arguments.len());
        let mut props_args = Vec::with_capacity(arguments.len());
        let mut labels_table: Option<String> = None;
        for arg in arguments {
            match &arg.value {
                Expression::Literal(turso_graph_cypher::Literal::Null) => {
                    id_args.push(lit_null());
                    labels_args.push(lit_null());
                    props_args.push(lit_null());
                }
                Expression::Variable(v) => match self.scope.vars.get(v) {
                    Some(VarBinding::OwnedNode {
                        alias,
                        id_col,
                        labels_col,
                        props_col,
                        labels_table: lt,
                    }) => {
                        id_args.push(qual(alias, id_col));
                        labels_args.push(qual(alias, labels_col));
                        props_args.push(qual(alias, props_col));
                        labels_table.get_or_insert_with(|| lt.clone());
                    }
                    _ => return false,
                },
                _ => return false,
            }
        }
        let Some(labels_table) = labels_table else {
            return false;
        };
        let id_expr = if id_args.len() == 1 {
            id_args.remove(0)
        } else {
            fn_call("coalesce", id_args)
        };
        let labels_expr = if labels_args.len() == 1 {
            labels_args.remove(0)
        } else {
            fn_call("coalesce", labels_args)
        };
        let props_expr = if props_args.len() == 1 {
            props_args.remove(0)
        } else {
            fn_call("coalesce", props_args)
        };
        let labels_alias = format!("_n_{col_alias}_labels");
        let props_alias = format!("_n_{col_alias}_props");
        non_agg_exprs.push(id_expr.clone());
        alias_map.insert(col_alias.to_owned(), id_expr.clone());
        columns.push(result_col(id_expr, Some(col_alias)));
        col_names.push(col_alias.to_owned());
        columns.push(result_col(labels_expr, Some(&labels_alias)));
        col_names.push(labels_alias.clone());
        columns.push(result_col(props_expr, Some(&props_alias)));
        col_names.push(props_alias.clone());
        exported.push((
            col_alias.to_owned(),
            ExportedKind::OwnedNode {
                labels_col: labels_alias,
                props_col: props_alias,
                labels_table,
            },
        ));
        true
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
                labels_table,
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

    pub(super) fn finish_projection(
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

        validate_projection_aggregates(&proj.items)?;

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
        if !proj.order_by.is_empty() {
            // Collect projected expressions and direct entity projections for
            // ORDER BY alias shadowing and DISTINCT / aggregation scope checks.
            let mut projected_entities: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut entity_renames: Vec<(String, VarBinding)> = Vec::new();
            let mut projected_exprs: Vec<(&Expression, String)> = Vec::new();
            let mut has_star = false;
            for (idx, item) in proj.items.iter().enumerate() {
                match item {
                    ProjectionItem::All(_) => has_star = true,
                    ProjectionItem::Expression { expression, alias } => {
                        let col_alias = projection_alias(expression, alias.as_ref(), idx);
                        if let Expression::Variable(v) = &expression.value {
                            if let Some(binding) = self.scope.vars.get(v) {
                                if matches!(
                                    binding,
                                    VarBinding::OwnedNode { .. }
                                        | VarBinding::OwnedEdge { .. }
                                        | VarBinding::AdoptedNode { .. }
                                        | VarBinding::AdoptedEdge { .. }
                                        | VarBinding::Path { .. }
                                ) {
                                    projected_entities.insert(col_alias.clone());
                                    if col_alias != *v {
                                        entity_renames.push((col_alias.clone(), binding.clone()));
                                    }
                                }
                            }
                        }
                        projected_exprs.push((&expression.value, col_alias));
                    }
                }
            }

            // Temporarily overlay projected aliases into scope so:
            // - `RETURN n.num AS n ORDER BY n + 2` resolves `n` to the alias
            // - `RETURN a AS n ORDER BY n.name` resolves `n` to the entity
            let saved_vars = self.scope.vars.clone();
            for (alias_name, aliased_expr) in alias_map {
                if !projected_entities.contains(alias_name) {
                    self.scope.vars.insert(
                        alias_name.clone(),
                        VarBinding::Scalar {
                            expr: aliased_expr.clone(),
                        },
                    );
                }
            }
            for (new_name, binding) in entity_renames {
                self.scope.vars.insert(new_name, binding);
            }

            let sort_result = (|| -> Result<()> {
                for sort in &proj.order_by {
                    let rewritten =
                        rewrite_projected_exprs(&sort.expression.value, &projected_exprs);
                    if (proj.distinct || has_agg) && !has_star {
                        let mut sort_vars = Vec::new();
                        collect_expr_vars(&rewritten, &mut sort_vars);
                        for v in sort_vars {
                            if !alias_map.contains_key(&v) && !projected_entities.contains(&v) {
                                return Err(crate::error::Error::cypher(
                                    crate::error::STATUS_SYNTAX_ERROR,
                                    format!("UndefinedVariable: `{v}` is not in scope in ORDER BY"),
                                ));
                            }
                        }
                    }
                    let expr = lower_expr(&rewritten, &mut self.scope)?;
                    let sort_key = self.scope.cypher_call(
                        crate::functions::FUNC_CYPHER_SORT_KEY,
                        "cypher_sort_key",
                        vec![expr],
                    );
                    order_by.push(sorted_col(sort_key, sort.descending));
                }
                Ok(())
            })();
            self.scope.vars = saved_vars;
            sort_result?;
        }

        let limit = match (&proj.limit, &proj.skip) {
            (Some(lim), Some(skip)) => Some(ast::Limit {
                expr: lower_skip_limit_expr(&lim.value, &mut self.scope)?,
                offset: Some(lower_skip_limit_expr(&skip.value, &mut self.scope)?),
            }),
            (Some(lim), None) => Some(ast::Limit {
                expr: lower_skip_limit_expr(&lim.value, &mut self.scope)?,
                offset: None,
            }),
            (None, Some(skip)) => Some(ast::Limit {
                expr: lit_int(-1),
                offset: Some(lower_skip_limit_expr(&skip.value, &mut self.scope)?),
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
}

fn lower_skip_limit_expr(
    expr: &Expression,
    scope: &mut crate::lower::expr::ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let mut vars = Vec::new();
    collect_expr_vars(expr, &mut vars);
    if !vars.is_empty() {
        return Err(crate::error::Error::cypher(
            crate::error::STATUS_SYNTAX_ERROR,
            format!(
                "NonConstantExpression: SKIP/LIMIT cannot reference variable `{}`",
                vars[0]
            ),
        ));
    }
    match expr {
        Expression::Literal(turso_graph_cypher::Literal::Integer(i)) if *i < 0 => {
            return Err(crate::error::Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                format!("NegativeIntegerArgument: SKIP/LIMIT cannot be negative ({i})"),
            ));
        }
        Expression::Unary {
            operator: turso_graph_cypher::UnaryOperator::Negate,
            operand,
        } => {
            if let Expression::Literal(turso_graph_cypher::Literal::Integer(i)) = &operand.value {
                if *i > 0 {
                    return Err(crate::error::Error::cypher(
                        crate::error::STATUS_SYNTAX_ERROR,
                        format!("NegativeIntegerArgument: SKIP/LIMIT cannot be negative (-{i})"),
                    ));
                }
            }
            if matches!(
                operand.value,
                Expression::Literal(turso_graph_cypher::Literal::Real(_))
            ) {
                return Err(crate::error::Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "InvalidArgumentType: SKIP/LIMIT requires an integer, not a float",
                ));
            }
        }
        Expression::Literal(turso_graph_cypher::Literal::Real(_))
        | Expression::Literal(turso_graph_cypher::Literal::Text(_))
        | Expression::Literal(turso_graph_cypher::Literal::Boolean(_)) => {
            return Err(crate::error::Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                "InvalidArgumentType: SKIP/LIMIT requires a non-negative integer",
            ));
        }
        _ => {}
    }
    let lowered = lower_expr(expr, scope)?;
    if matches!(
        expr,
        Expression::Literal(turso_graph_cypher::Literal::Integer(i)) if *i >= 0
    ) {
        return Ok(lowered);
    }
    Ok(scope.cypher_call(
        crate::functions::FUNC_CYPHER_LIMIT_INT,
        "cypher_limit_int",
        vec![lowered],
    ))
}

fn validate_projection_aggregates(items: &[ProjectionItem]) -> Result<()> {
    let has_star = items.iter().any(|i| matches!(i, ProjectionItem::All(_)));
    let mut grouping_vars = std::collections::HashSet::new();
    let mut grouping_props = std::collections::HashSet::new();
    for item in items {
        if let ProjectionItem::Expression { expression, .. } = item {
            if !contains_aggregate(&expression.value) {
                match &expression.value {
                    Expression::Variable(v) => {
                        grouping_vars.insert(v.as_str());
                    }
                    Expression::Property { entity, name } => {
                        if let Expression::Variable(v) = &entity.value {
                            grouping_props.insert((v.as_str(), name.value.as_str()));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for item in items {
        if let ProjectionItem::Expression { expression, .. } = item {
            if contains_aggregate(&expression.value) {
                check_expr_outside_aggregates(
                    &expression.value,
                    has_star,
                    &grouping_vars,
                    &grouping_props,
                )?;
            }
        }
    }
    Ok(())
}

fn is_agg_call(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Function { name, .. }
            if matches!(
                name.value.to_ascii_lowercase().as_str(),
                "count"
                    | "sum"
                    | "avg"
                    | "min"
                    | "max"
                    | "collect"
                    | "stdev"
                    | "stdevp"
                    | "percentilecont"
                    | "percentiledisc"
            )
    )
}

fn check_expr_outside_aggregates(
    expr: &Expression,
    has_star: bool,
    grouping_vars: &std::collections::HashSet<&str>,
    grouping_props: &std::collections::HashSet<(&str, &str)>,
) -> Result<()> {
    if is_agg_call(expr) {
        return Ok(());
    }
    match expr {
        Expression::Variable(v) => {
            if !has_star && !grouping_vars.contains(v.as_str()) {
                return Err(crate::error::Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!("AmbiguousAggregationExpression: variable `{v}` is not a grouping key"),
                ));
            }
        }
        Expression::Property { entity, name } => {
            if let Expression::Variable(v) = &entity.value {
                if !has_star
                    && !grouping_vars.contains(v.as_str())
                    && !grouping_props.contains(&(v.as_str(), name.value.as_str()))
                {
                    return Err(crate::error::Error::cypher(
                        crate::error::STATUS_SYNTAX_ERROR,
                        format!(
                            "AmbiguousAggregationExpression: `{v}.{}` is not a grouping key",
                            name.value
                        ),
                    ));
                }
                return Ok(());
            }
            check_expr_outside_aggregates(&entity.value, has_star, grouping_vars, grouping_props)?;
        }
        Expression::Binary { left, right, .. } => {
            check_expr_outside_aggregates(&left.value, has_star, grouping_vars, grouping_props)?;
            check_expr_outside_aggregates(&right.value, has_star, grouping_vars, grouping_props)?;
        }
        Expression::Unary { operand, .. }
        | Expression::HasLabels { operand, .. }
        | Expression::Cast { operand, .. } => {
            check_expr_outside_aggregates(&operand.value, has_star, grouping_vars, grouping_props)?;
        }
        Expression::Function { arguments, .. } => {
            for arg in arguments {
                check_expr_outside_aggregates(&arg.value, has_star, grouping_vars, grouping_props)?;
            }
        }
        Expression::List(items) => {
            for item in items {
                check_expr_outside_aggregates(
                    &item.value,
                    has_star,
                    grouping_vars,
                    grouping_props,
                )?;
            }
        }
        Expression::Map(entries) => {
            for (_, v) in entries {
                check_expr_outside_aggregates(&v.value, has_star, grouping_vars, grouping_props)?;
            }
        }
        Expression::Index { base, index } => {
            check_expr_outside_aggregates(&base.value, has_star, grouping_vars, grouping_props)?;
            check_expr_outside_aggregates(&index.value, has_star, grouping_vars, grouping_props)?;
        }
        Expression::Slice { base, from, to } => {
            check_expr_outside_aggregates(&base.value, has_star, grouping_vars, grouping_props)?;
            if let Some(f) = from {
                check_expr_outside_aggregates(&f.value, has_star, grouping_vars, grouping_props)?;
            }
            if let Some(t) = to {
                check_expr_outside_aggregates(&t.value, has_star, grouping_vars, grouping_props)?;
            }
        }
        Expression::Case {
            subject,
            branches,
            default,
        } => {
            if let Some(s) = subject {
                check_expr_outside_aggregates(&s.value, has_star, grouping_vars, grouping_props)?;
            }
            for (c, t) in branches {
                check_expr_outside_aggregates(&c.value, has_star, grouping_vars, grouping_props)?;
                check_expr_outside_aggregates(&t.value, has_star, grouping_vars, grouping_props)?;
            }
            if let Some(d) = default {
                check_expr_outside_aggregates(&d.value, has_star, grouping_vars, grouping_props)?;
            }
        }
        _ => {}
    }
    Ok(())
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

pub(super) fn collect_expr_vars(expr: &Expression, out: &mut Vec<String>) {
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

pub(super) fn projection_alias(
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

fn rewrite_projected_exprs(expr: &Expression, projected: &[(&Expression, String)]) -> Expression {
    for (proj_expr, alias) in projected {
        if expr_eq_ignore_span(expr, proj_expr) {
            return Expression::Variable(alias.clone());
        }
    }
    match expr {
        Expression::Property { entity, name } => Expression::Property {
            entity: Box::new(Spanned::new(
                rewrite_projected_exprs(&entity.value, projected),
                entity.span,
            )),
            name: name.clone(),
        },
        Expression::Binary {
            left,
            operator,
            right,
        } => Expression::Binary {
            left: Box::new(Spanned::new(
                rewrite_projected_exprs(&left.value, projected),
                left.span,
            )),
            operator: *operator,
            right: Box::new(Spanned::new(
                rewrite_projected_exprs(&right.value, projected),
                right.span,
            )),
        },
        Expression::Unary { operator, operand } => Expression::Unary {
            operator: *operator,
            operand: Box::new(Spanned::new(
                rewrite_projected_exprs(&operand.value, projected),
                operand.span,
            )),
        },
        Expression::Index { base, index } => Expression::Index {
            base: Box::new(Spanned::new(
                rewrite_projected_exprs(&base.value, projected),
                base.span,
            )),
            index: Box::new(Spanned::new(
                rewrite_projected_exprs(&index.value, projected),
                index.span,
            )),
        },
        Expression::Function {
            name,
            distinct,
            star,
            arguments,
        } => Expression::Function {
            name: name.clone(),
            distinct: *distinct,
            star: *star,
            arguments: arguments
                .iter()
                .map(|a| Spanned::new(rewrite_projected_exprs(&a.value, projected), a.span))
                .collect(),
        },
        Expression::Case {
            subject,
            branches,
            default,
        } => Expression::Case {
            subject: subject.as_ref().map(|s| {
                Box::new(Spanned::new(
                    rewrite_projected_exprs(&s.value, projected),
                    s.span,
                ))
            }),
            branches: branches
                .iter()
                .map(|(c, t)| {
                    (
                        Spanned::new(rewrite_projected_exprs(&c.value, projected), c.span),
                        Spanned::new(rewrite_projected_exprs(&t.value, projected), t.span),
                    )
                })
                .collect(),
            default: default.as_ref().map(|d| {
                Box::new(Spanned::new(
                    rewrite_projected_exprs(&d.value, projected),
                    d.span,
                ))
            }),
        },
        Expression::List(items) => Expression::List(
            items
                .iter()
                .map(|i| Spanned::new(rewrite_projected_exprs(&i.value, projected), i.span))
                .collect(),
        ),
        Expression::Map(entries) => Expression::Map(
            entries
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        Spanned::new(rewrite_projected_exprs(&v.value, projected), v.span),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn expr_eq_ignore_span(a: &Expression, b: &Expression) -> bool {
    match (a, b) {
        (Expression::Variable(x), Expression::Variable(y)) => x == y,
        (Expression::Literal(x), Expression::Literal(y)) => x == y,
        (Expression::Parameter(x), Expression::Parameter(y)) => x == y,
        (
            Expression::Property {
                entity: ea,
                name: na,
            },
            Expression::Property {
                entity: eb,
                name: nb,
            },
        ) => na.value == nb.value && expr_eq_ignore_span(&ea.value, &eb.value),
        (
            Expression::Binary {
                left: la,
                operator: oa,
                right: ra,
            },
            Expression::Binary {
                left: lb,
                operator: ob,
                right: rb,
            },
        ) => {
            oa == ob
                && expr_eq_ignore_span(&la.value, &lb.value)
                && expr_eq_ignore_span(&ra.value, &rb.value)
        }
        (
            Expression::Unary {
                operator: oa,
                operand: xa,
            },
            Expression::Unary {
                operator: ob,
                operand: xb,
            },
        ) => oa == ob && expr_eq_ignore_span(&xa.value, &xb.value),
        (
            Expression::Index {
                base: ba,
                index: ia,
            },
            Expression::Index {
                base: bb,
                index: ib,
            },
        ) => expr_eq_ignore_span(&ba.value, &bb.value) && expr_eq_ignore_span(&ia.value, &ib.value),
        (
            Expression::Function {
                name: na,
                distinct: da,
                star: sa,
                arguments: aa,
            },
            Expression::Function {
                name: nb,
                distinct: db,
                star: sb,
                arguments: ab,
            },
        ) => {
            na.value.eq_ignore_ascii_case(&nb.value)
                && da == db
                && sa == sb
                && aa.len() == ab.len()
                && aa
                    .iter()
                    .zip(ab.iter())
                    .all(|(x, y)| expr_eq_ignore_span(&x.value, &y.value))
        }
        (Expression::List(la), Expression::List(lb)) => {
            la.len() == lb.len()
                && la
                    .iter()
                    .zip(lb.iter())
                    .all(|(x, y)| expr_eq_ignore_span(&x.value, &y.value))
        }
        _ => false,
    }
}
