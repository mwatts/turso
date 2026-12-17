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

mod call_proc;
mod pattern;
mod projection;
mod vlp;

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{
    Clause, Expression, PathPattern, Pattern, PatternElement, ProjectionClause, ProjectionItem,
    Query, Spanned,
};

use crate::error::{Error, Result};
use crate::lower::ast_builder::{
    and_all, bin, exists, fn_call, fn_call_star, join_cross, join_inner, join_left, lit_int,
    lit_text, name, one_select, qual, result_col, select_from_one, subquery, table_ref,
};
use crate::lower::expr::{lower_expr, ExprScope, VarBinding};
use crate::lower::{CompiledQuery, LowerOptions};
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
        options.clone(),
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
            options.clone(),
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
            options: outer_scope.options.clone(),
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
        inline_with: true,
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

/// Lowers a full correlated `EXISTS { <query> }` or `COUNT { <query> }`
/// subquery against the active outer `ExprScope`.
pub(crate) fn lower_query_subquery(
    graph: &RegisteredGraph,
    outer_scope: &mut ExprScope<'_>,
    query: &Query,
    count: bool,
) -> Result<Box<ast::Expr>> {
    let has_return = |clauses: &[Spanned<Clause>]| -> bool {
        clauses
            .last()
            .is_some_and(|c| matches!(c.value, Clause::Return(_)))
    };
    if !query.unions.is_empty() {
        let first_has_ret = has_return(&query.clauses);
        if query
            .unions
            .iter()
            .any(|b| has_return(&b.clauses) != first_has_ret)
        {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                "All subqueries in a UNION must either all include RETURN or all omit RETURN",
            ));
        }
    }
    let ensure_return = |clauses: &[Spanned<Clause>]| -> Vec<Spanned<Clause>> {
        if has_return(clauses) {
            clauses.to_vec()
        } else {
            let mut out = clauses.to_vec();
            let sp = query.span;
            out.push(Spanned::new(
                Clause::Return(ProjectionClause {
                    distinct: false,
                    items: vec![ProjectionItem::Expression {
                        expression: Spanned::new(
                            Expression::Literal(turso_graph_cypher::Literal::Integer(1)),
                            sp,
                        ),
                        alias: Some(Spanned::new("_ok".to_owned(), sp)),
                    }],
                    predicate: None,
                    order_by: Vec::new(),
                    skip: None,
                    limit: None,
                }),
                sp,
            ));
            out
        }
    };

    let mut sub_ctes = Vec::new();
    let mut sub_recursive = false;
    let outer_vars = outer_scope.vars.clone();
    let first_clauses = ensure_return(&query.clauses);
    let (first, _, _) = lower_branch_with_vars(
        graph,
        &first_clauses,
        outer_scope.options.clone(),
        &mut sub_ctes,
        &mut sub_recursive,
        &mut outer_scope.alias_seq,
        &mut outer_scope.params,
        &mut outer_scope.param_order,
        Some(outer_vars.clone()),
        false,
    )?;

    let mut compounds = Vec::with_capacity(query.unions.len());
    for branch in &query.unions {
        let branch_clauses = ensure_return(&branch.clauses);
        let (sel, _, _) = lower_branch_with_vars(
            graph,
            &branch_clauses,
            outer_scope.options.clone(),
            &mut sub_ctes,
            &mut sub_recursive,
            &mut outer_scope.alias_seq,
            &mut outer_scope.params,
            &mut outer_scope.param_order,
            Some(outer_vars.clone()),
            false,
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

    let with = (!sub_ctes.is_empty()).then_some(ast::With {
        recursive: sub_recursive,
        ctes: sub_ctes,
    });
    let inner_select = ast::Select {
        with,
        body: ast::SelectBody {
            select: first.body.select,
            compounds,
        },
        order_by: first.order_by,
        limit: first.limit,
    };

    if count {
        let cnt_alias = outer_scope.fresh_alias("cnt");
        let count_sel = select_from_one(
            None,
            one_select(
                false,
                vec![result_col(fn_call_star("count"), None)],
                Some(ast::FromClause {
                    select: Box::new(ast::SelectTable::Select {
                        select: inner_select,
                        alias: Some(ast::As::As(name(&cnt_alias))),
                        lateral: false,
                    }),
                    joins: Vec::new(),
                }),
                None,
                None,
            ),
            Vec::new(),
            None,
        );
        Ok(subquery(count_sel))
    } else {
        Ok(exists(inner_select))
    }
}

/// Compiles a correlated pattern comprehension
/// `[ [p =] (a)-[r]->(b) [WHERE pred] | proj ]` into a scalar subquery
/// `coalesce((SELECT json_group_array(<proj>) FROM ... WHERE ...), '[]')`.
pub(crate) fn lower_pattern_comprehension(
    graph: &RegisteredGraph,
    outer_scope: &mut ExprScope<'_>,
    path: &PathPattern,
    predicate: Option<&Spanned<Expression>>,
    projection: &Expression,
) -> Result<Box<ast::Expr>> {
    let mut local_ctes = Vec::new();
    let mut local_recursive = false;
    let mut stage = StageBuilder::new(
        graph,
        outer_scope.options.clone(),
        &mut local_ctes,
        &mut local_recursive,
        outer_scope.alias_seq,
        std::mem::take(&mut outer_scope.params),
        std::mem::take(&mut outer_scope.param_order),
    );
    stage.scope.vars.clone_from(&outer_scope.vars);

    let result = (|| -> Result<ast::Select> {
        let mut edge_ids = Vec::new();
        stage.lower_path(path, false, &mut edge_ids)?;
        for i in 0..edge_ids.len() {
            for j in (i + 1)..edge_ids.len() {
                stage.predicates.push(bin(
                    edge_ids[i].clone(),
                    ast::Operator::NotEquals,
                    edge_ids[j].clone(),
                ));
            }
        }
        if let Some(pred) = predicate {
            let cond = lower_expr(&pred.value, &mut stage.scope)?;
            stage.predicates.push(cond);
        }
        let raw_proj = lower_expr(projection, &mut stage.scope)?;
        let proj_is_json = matches!(
            projection,
            Expression::List(_)
                | Expression::Map(_)
                | Expression::MapProjection { .. }
                | Expression::ListComprehension { .. }
                | Expression::PatternComprehension { .. }
        ) || matches!(
            projection,
            Expression::Variable(v)
                if matches!(stage.scope.vars.get(v), Some(VarBinding::Path { .. }))
        );
        let proj_expr = if proj_is_json {
            fn_call("json", vec![raw_proj])
        } else {
            raw_proj
        };
        let from = stage.base.take().map(|select| ast::FromClause {
            select,
            joins: std::mem::take(&mut stage.joins),
        });
        let where_clause = and_all(std::mem::take(&mut stage.predicates));
        let with = (!stage.ctes.is_empty()).then(|| ast::With {
            recursive: *stage.recursive,
            ctes: std::mem::take(stage.ctes),
        });
        Ok(select_from_one(
            with,
            one_select(
                false,
                vec![result_col(
                    fn_call("json_group_array", vec![proj_expr]),
                    None,
                )],
                from,
                where_clause,
                None,
            ),
            Vec::new(),
            None,
        ))
    })();

    outer_scope.params = stage.scope.params;
    outer_scope.param_order = stage.scope.param_order;
    outer_scope.alias_seq = stage.scope.alias_seq;

    let sel = result?;
    Ok(fn_call("coalesce", vec![subquery(sel), lit_text("[]")]))
}

pub(super) struct StageBuilder<'a> {
    pub(super) graph: &'a RegisteredGraph,
    pub(super) scope: ExprScope<'a>,
    pub(super) base: Option<Box<ast::SelectTable>>,
    pub(super) joins: Vec<ast::JoinedSelectTable>,
    #[expect(clippy::vec_box, reason = "turso_ast expressions are stored boxed")]
    pub(super) predicates: Vec<Box<ast::Expr>>,
    pub(super) ctes: &'a mut Vec<ast::CommonTableExpr>,
    pub(super) recursive: &'a mut bool,
    pub(super) inline_with: bool,
}

impl<'a> StageBuilder<'a> {
    pub(super) fn new(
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
            inline_with: false,
        }
    }

    pub(super) fn fresh_alias(&mut self, prefix: &str) -> String {
        self.scope.fresh_alias(prefix)
    }

    pub(super) fn push_table(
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

    pub(super) fn push_filter(&mut self, pred: Box<ast::Expr>, optional: bool) {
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

pub(super) type LoweredBranch = (
    ast::Select,
    Vec<turso_graph_ir::ValueType>,
    Vec<(String, ExportedKind)>,
);

pub(super) enum ExportedKind {
    Scalar,
    OwnedNode {
        labels_col: String,
        props_col: String,
        labels_table: String,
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

pub(super) struct BoundNode {
    alias: String,
    id_col: String,
    props_col: String,
    owned: bool,
    labels_table: String,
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
pub(super) fn lower_branch_with_vars(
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
    stage.inline_with = is_correlated_subquery;
    if let Some(vars) = initial_vars {
        stage.scope.vars = vars;
    }

    let result = (|| -> Result<LoweredBranch> {
        for (idx, clause) in clauses.iter().enumerate() {
            match &clause.value {
                Clause::Match(m) => stage.lower_match(m)?,
                Clause::Unwind(u) => stage.lower_unwind(&u.expression.value, &u.alias.value)?,
                Clause::CallSubquery(sub) => stage.lower_call_subquery(sub)?,
                Clause::Call(call) => {
                    let is_standalone = clauses.len() == 1;
                    let is_final = idx + 1 == clauses.len();
                    if let Some(done) = stage.lower_call_procedure(
                        call,
                        is_standalone,
                        is_final,
                        export_entities,
                    )? {
                        return Ok(done);
                    }
                }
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

pub(super) fn owned_label_exists(
    lbl_table: &str,
    node_alias: &str,
    node_id_col: &str,
    label: &str,
    lbl_alias: &str,
) -> Box<ast::Expr> {
    exists(select_from_one(
        None,
        one_select(
            false,
            vec![result_col(lit_int(1), None)],
            Some(ast::FromClause {
                select: table_ref(lbl_table, Some(lbl_alias)),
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

pub(super) fn resolve_adopted_node_source<'a>(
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

pub(super) fn resolve_adopted_rel_source<'a>(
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

pub(super) fn extract_binary_role_cols(source: &RegisteredSource) -> Result<(String, String)> {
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
