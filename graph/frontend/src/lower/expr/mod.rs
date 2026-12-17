//! Direct Cypher `Expression` -> `turso_ast::Expr` compiler.

mod binary;
mod call;
mod collection;

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{
    BinaryOperator, Expression, Literal, MapProjectionItem, Pattern, PatternElement, Spanned,
    UnaryOperator,
};

use crate::error::{Error, Result};
use crate::functions::{FUNC_CYPHER_PROP_GET, FUNC_CYPHER_SPECIAL_FLOAT};
use crate::lower::ast_builder::{
    bin, fn_call, is_not_null, is_null, json_path_literal, lit_bool, lit_int, lit_null, lit_real,
    lit_text, param_named, qual, unary,
};
use crate::lower::LowerOptions;
use crate::schema_state::RegisteredGraph;

use binary::{lower_binary, lower_has_labels};
pub(crate) use call::lower_function;
use collection::{
    lower_index, lower_list_comprehension, lower_map_projection, lower_quantifier, lower_reduce,
    lower_slice,
};

/// How a bound Cypher variable is represented in the active SQL `FROM` scope.
#[derive(Debug, Clone)]
pub(crate) enum VarBinding {
    /// Owned node row in `g_<graph>_nodes` (or carried through a `WITH` CTE).
    OwnedNode {
        alias: String,
        id_col: String,
        labels_col: String,
        props_col: String,
        labels_table: String,
    },
    /// Owned edge row in `g_<graph>_edges` (or carried through a `WITH` CTE).
    OwnedEdge {
        alias: String,
        id_col: String,
        type_col: String,
        src_col: String,
        dst_col: String,
        props_col: String,
    },
    /// Adopted SQLite node table row aliased as `alias`.
    AdoptedNode {
        alias: String,
        id_col: String,
        source_name: String,
    },
    /// Adopted SQLite relationship table row aliased as `alias`.
    AdoptedEdge {
        alias: String,
        id_col: String,
        start_col: String,
        end_col: String,
        source_name: String,
    },
    /// Bound path variable `p = (a)-[:R]->(b)` represented as a JSON object
    /// `{"nodes":[...],"relationships":[...]}`.
    Path {
        nodes_expr: Box<ast::Expr>,
        rels_expr: Box<ast::Expr>,
        hops_expr: Box<ast::Expr>,
        null_guard: Option<Box<ast::Expr>>,
    },
    /// Scalar / projected column (from `WITH`, `UNWIND`, `CALL`, or quantifier).
    Scalar { expr: Box<ast::Expr> },
}

impl VarBinding {
    pub(crate) fn owned_node_table(alias: String, labels_table: String) -> Self {
        Self::OwnedNode {
            alias,
            id_col: "id".to_owned(),
            labels_col: "labels".to_owned(),
            props_col: "props".to_owned(),
            labels_table,
        }
    }

    pub(crate) fn owned_edge_table(alias: String) -> Self {
        Self::OwnedEdge {
            alias,
            id_col: "id".to_owned(),
            type_col: "type".to_owned(),
            src_col: "src".to_owned(),
            dst_col: "dst".to_owned(),
            props_col: "props".to_owned(),
        }
    }
}

/// Active variable bindings, alias generator, and parameter numbering during
/// expression lowering.
pub(crate) struct ExprScope<'a> {
    pub(crate) options: LowerOptions,
    pub(crate) graph: Option<&'a RegisteredGraph>,
    pub(crate) vars: HashMap<String, VarBinding>,
    pub(crate) params: HashMap<String, u32>,
    pub(crate) param_order: Vec<String>,
    pub(crate) alias_seq: usize,
}

impl<'a> ExprScope<'a> {
    pub(crate) fn new(options: LowerOptions, graph: Option<&'a RegisteredGraph>) -> Self {
        Self {
            options,
            graph,
            vars: HashMap::new(),
            params: HashMap::new(),
            param_order: Vec::new(),
            alias_seq: 0,
        }
    }

    pub(crate) fn fresh_alias(&mut self, prefix: &str) -> String {
        let id = self.alias_seq;
        self.alias_seq += 1;
        format!("_{prefix}{id}")
    }

    pub(crate) fn param_index(&mut self, raw_name: &str) -> u32 {
        let key = raw_name.strip_prefix('$').unwrap_or(raw_name);
        if let Some(&idx) = self.params.get(key) {
            return idx;
        }
        let next = self.param_order.len() as u32 + 1;
        self.params.insert(key.to_owned(), next);
        self.param_order.push(key.to_owned());
        next
    }

    #[expect(
        clippy::vec_box,
        reason = "turso_ast::Expr::FunctionCall takes Vec<Box<Expr>>"
    )]
    pub(crate) fn cypher_call(
        &self,
        _func_id: ast::FunctionId,
        func_name: &str,
        args: Vec<Box<ast::Expr>>,
    ) -> Box<ast::Expr> {
        let _ = self.options.use_typed_calls;
        fn_call(func_name, args)
    }
}

/// Lowers one Cypher expression into `turso_ast::Expr`.
pub(crate) fn lower_expr(expr: &Expression, scope: &mut ExprScope<'_>) -> Result<Box<ast::Expr>> {
    match expr {
        Expression::Literal(lit) => Ok(lower_literal(lit)),
        Expression::Variable(var) => lower_variable(var, scope),
        Expression::Parameter(p) => {
            let idx = scope.param_index(p);
            Ok(param_named(idx, p))
        }
        Expression::Property { entity, name: prop } => {
            lower_property(&entity.value, &prop.value, scope)
        }
        Expression::Binary {
            left,
            operator,
            right,
        } => lower_binary(&left.value, *operator, &right.value, scope),
        Expression::Unary { operator, operand } => {
            if matches!(operator, UnaryOperator::Not) {
                validate_boolean_operand(&operand.value)?;
            }
            let inner = lower_expr(&operand.value, scope)?;
            Ok(match operator {
                UnaryOperator::Not => unary(ast::UnaryOperator::Not, inner),
                UnaryOperator::Negate => unary(ast::UnaryOperator::Negative, inner),
                UnaryOperator::Plus => inner,
                UnaryOperator::IsNull => is_null(inner),
                UnaryOperator::IsNotNull => is_not_null(inner),
            })
        }
        Expression::Case {
            subject,
            branches,
            default,
        } => {
            let base = subject
                .as_deref()
                .map(|s| lower_expr(&s.value, scope))
                .transpose()?;
            let mut when_then_pairs = Vec::with_capacity(branches.len());
            for (cond, then_expr) in branches {
                when_then_pairs.push((
                    lower_expr(&cond.value, scope)?,
                    lower_expr(&then_expr.value, scope)?,
                ));
            }
            let else_expr = default
                .as_deref()
                .map(|d| lower_expr(&d.value, scope))
                .transpose()?;
            Ok(Box::new(ast::Expr::Case {
                base,
                when_then_pairs,
                else_expr,
            }))
        }
        Expression::List(items) => {
            let mut lowered = Vec::with_capacity(items.len());
            for item in items {
                lowered.push(lower_expr(&item.value, scope)?);
            }
            Ok(fn_call("json_array", lowered))
        }
        Expression::Map(entries) => {
            let mut args = Vec::with_capacity(entries.len() * 2);
            for (k, v) in entries {
                args.push(lit_text(&k.value));
                args.push(lower_expr(&v.value, scope)?);
            }
            Ok(fn_call("json_object", args))
        }
        Expression::HasLabels { operand, labels } => {
            lower_has_labels(&operand.value, labels, scope)
        }
        Expression::Index { base, index } => lower_index(&base.value, &index.value, scope),
        Expression::Slice { base, from, to } => {
            lower_slice(&base.value, from.as_deref(), to.as_deref(), scope)
        }
        Expression::ListComprehension {
            variable,
            list,
            predicate,
            map,
        } => lower_list_comprehension(
            &variable.value,
            &list.value,
            predicate.as_deref(),
            map.as_deref(),
            scope,
        ),
        Expression::PatternComprehension {
            path,
            predicate,
            projection,
        } => {
            let graph = scope.graph.ok_or_else(|| {
                Error::not_supported("pattern comprehension requires an active graph context")
            })?;
            crate::lower::read::lower_pattern_comprehension(
                graph,
                scope,
                path,
                predicate.as_deref(),
                &projection.value,
            )
        }
        Expression::MapProjection { variable, items } => {
            lower_map_projection(&variable.value, items, scope)
        }
        Expression::Reduce {
            accumulator,
            initial,
            variable,
            list,
            expression,
        } => lower_reduce(
            &accumulator.value,
            &initial.value,
            &variable.value,
            &list.value,
            &expression.value,
            scope,
        ),
        Expression::PatternSubquery {
            count,
            paths,
            predicate,
        } => {
            let graph = scope.graph.ok_or_else(|| {
                Error::not_supported("pattern subquery requires an active graph context")
            })?;
            crate::lower::read::lower_pattern_subquery(
                graph,
                scope,
                paths,
                predicate.as_deref(),
                *count,
            )
        }
        Expression::QuerySubquery { count, query } => {
            let graph = scope.graph.ok_or_else(|| {
                Error::not_supported("query subquery requires an active graph context")
            })?;
            crate::lower::read::lower_query_subquery(graph, scope, query, *count)
        }
        Expression::PatternPredicate { path } => {
            if path.steps.is_empty() {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "InvalidArgumentType: single-node pattern cannot be used as a predicate",
                ));
            }
            if let Some(var) = &path.start.variable {
                if !scope.vars.contains_key(&var.value) {
                    return Err(Error::cypher(
                        crate::error::STATUS_SYNTAX_ERROR,
                        format!(
                            "UndefinedVariable: variable `{}` is not defined in pattern predicate",
                            var.value
                        ),
                    ));
                }
            }
            for (rel, node) in &path.steps {
                if let Some(var) = &rel.variable {
                    if !scope.vars.contains_key(&var.value) {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            format!(
                                "UndefinedVariable: variable `{}` is not defined in pattern predicate",
                                var.value
                            ),
                        ));
                    }
                }
                if let Some(var) = &node.variable {
                    if !scope.vars.contains_key(&var.value) {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            format!(
                                "UndefinedVariable: variable `{}` is not defined in pattern predicate",
                                var.value
                            ),
                        ));
                    }
                }
            }
            let graph = scope.graph.ok_or_else(|| {
                Error::not_supported("pattern predicate requires an active graph context")
            })?;
            let pattern = Pattern {
                elements: vec![PatternElement::Path((**path).clone())],
                span: path.span,
            };
            crate::lower::read::lower_pattern_subquery(graph, scope, &pattern, None, false)
        }
        Expression::Function {
            name: fn_name,
            arguments,
            distinct,
            star,
        } => lower_function(&fn_name.value, arguments, *distinct, *star, scope),
        Expression::Quantifier {
            kind,
            variable,
            list,
            predicate,
        } => lower_quantifier(*kind, &variable.value, &list.value, &predicate.value, scope),
        Expression::Cast { operand, type_name } => {
            let inner = lower_expr(&operand.value, scope)?;
            let ty_lc = type_name.value.to_ascii_lowercase();
            if matches!(ty_lc.as_str(), "vector" | "halfvec" | "sparsevec") {
                return Ok(fn_call("vector", vec![inner]));
            }
            Ok(Box::new(ast::Expr::Cast {
                expr: inner,
                type_name: Some(ast::Type {
                    name: type_name.value.clone(),
                    size: None,
                    array_dimensions: 0,
                }),
            }))
        }
    }
}

/// Infers the logical `turso_graph_ir::ValueType` of a Cypher expression from
/// its active variable bindings and AST shape (used for entity/boolean result
/// formatting).
pub(crate) fn infer_expr_type(
    expr: &Expression,
    vars: &HashMap<String, VarBinding>,
) -> turso_graph_ir::ValueType {
    match expr {
        Expression::Literal(Literal::Boolean(_))
        | Expression::HasLabels { .. }
        | Expression::Quantifier { .. }
        | Expression::PatternPredicate { .. } => turso_graph_ir::ValueType::Boolean,
        Expression::PatternSubquery { count: false, .. }
        | Expression::QuerySubquery { count: false, .. } => turso_graph_ir::ValueType::Boolean,
        Expression::PatternSubquery { count: true, .. }
        | Expression::QuerySubquery { count: true, .. } => turso_graph_ir::ValueType::Integer,
        Expression::Unary {
            operator: UnaryOperator::Not | UnaryOperator::IsNull | UnaryOperator::IsNotNull,
            ..
        } => turso_graph_ir::ValueType::Boolean,
        Expression::Binary {
            operator:
                BinaryOperator::Or
                | BinaryOperator::Xor
                | BinaryOperator::And
                | BinaryOperator::Equal
                | BinaryOperator::NotEqual
                | BinaryOperator::Less
                | BinaryOperator::LessOrEqual
                | BinaryOperator::Greater
                | BinaryOperator::GreaterOrEqual
                | BinaryOperator::In
                | BinaryOperator::StartsWith
                | BinaryOperator::EndsWith
                | BinaryOperator::Contains
                | BinaryOperator::RegexMatch
                | BinaryOperator::JsonExists
                | BinaryOperator::JsonExistsAny
                | BinaryOperator::JsonExistsAll
                | BinaryOperator::JsonContains
                | BinaryOperator::JsonContainedBy,
            ..
        } => turso_graph_ir::ValueType::Boolean,
        Expression::Variable(v) => match vars.get(v) {
            Some(VarBinding::OwnedNode { .. } | VarBinding::AdoptedNode { .. }) => {
                turso_graph_ir::ValueType::Node
            }
            Some(VarBinding::OwnedEdge { .. } | VarBinding::AdoptedEdge { .. }) => {
                turso_graph_ir::ValueType::Relationship
            }
            Some(VarBinding::Path { .. }) => turso_graph_ir::ValueType::Path,
            _ => turso_graph_ir::ValueType::Any,
        },
        Expression::Function { name, .. } => {
            let lc = name.value.to_ascii_lowercase();
            match lc.as_str() {
                "toboolean" | "tobooleanornull" | "isempty" | "exists" => {
                    turso_graph_ir::ValueType::Boolean
                }
                "startnode" | "endnode" => turso_graph_ir::ValueType::Node,
                "shortestpath" | "shortest_path" => turso_graph_ir::ValueType::Path,
                _ => turso_graph_ir::ValueType::Any,
            }
        }
        _ => turso_graph_ir::ValueType::Any,
    }
}

/// Returns true if `expr` contains an aggregate function call.
pub(crate) fn contains_aggregate(expr: &Expression) -> bool {
    match expr {
        Expression::Function {
            name, arguments, ..
        } => {
            let lc = name.value.to_ascii_lowercase();
            matches!(
                lc.as_str(),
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
            ) || arguments.iter().any(|a| contains_aggregate(&a.value))
        }
        Expression::Binary { left, right, .. } => {
            contains_aggregate(&left.value) || contains_aggregate(&right.value)
        }
        Expression::Unary { operand, .. }
        | Expression::HasLabels { operand, .. }
        | Expression::Cast { operand, .. } => contains_aggregate(&operand.value),
        Expression::Property { entity, .. } => contains_aggregate(&entity.value),
        Expression::Index { base, index } => {
            contains_aggregate(&base.value) || contains_aggregate(&index.value)
        }
        Expression::Slice { base, from, to } => {
            contains_aggregate(&base.value)
                || from
                    .as_deref()
                    .is_some_and(|e| contains_aggregate(&e.value))
                || to.as_deref().is_some_and(|e| contains_aggregate(&e.value))
        }
        Expression::ListComprehension {
            list,
            predicate,
            map,
            ..
        } => {
            contains_aggregate(&list.value)
                || predicate
                    .as_deref()
                    .is_some_and(|e| contains_aggregate(&e.value))
                || map.as_deref().is_some_and(|e| contains_aggregate(&e.value))
        }
        Expression::Reduce {
            initial,
            list,
            expression,
            ..
        } => {
            contains_aggregate(&initial.value)
                || contains_aggregate(&list.value)
                || contains_aggregate(&expression.value)
        }
        Expression::Case {
            subject,
            branches,
            default,
        } => {
            subject
                .as_deref()
                .is_some_and(|s| contains_aggregate(&s.value))
                || branches
                    .iter()
                    .any(|(c, t)| contains_aggregate(&c.value) || contains_aggregate(&t.value))
                || default
                    .as_deref()
                    .is_some_and(|d| contains_aggregate(&d.value))
        }
        Expression::List(items) => items.iter().any(|i| contains_aggregate(&i.value)),
        Expression::Map(entries) => entries.iter().any(|(_, v)| contains_aggregate(&v.value)),
        Expression::MapProjection { items, .. } => items.iter().any(|item| match item {
            MapProjectionItem::Literal { value, .. } => contains_aggregate(&value.value),
            _ => false,
        }),
        Expression::PatternComprehension {
            predicate,
            projection,
            ..
        } => {
            predicate
                .as_deref()
                .is_some_and(|p| contains_aggregate(&p.value))
                || contains_aggregate(&projection.value)
        }
        _ => false,
    }
}

fn lower_literal(lit: &Literal) -> Box<ast::Expr> {
    match lit {
        Literal::Null => lit_null(),
        Literal::Boolean(b) => lit_bool(*b),
        Literal::Integer(i) => lit_int(*i),
        Literal::Real(f) => lit_real(*f),
        Literal::Text(s) => lit_text(s),
    }
}

pub(super) fn lower_variable(var: &str, scope: &ExprScope<'_>) -> Result<Box<ast::Expr>> {
    match scope.vars.get(var) {
        Some(VarBinding::OwnedNode { alias, id_col, .. })
        | Some(VarBinding::OwnedEdge { alias, id_col, .. })
        | Some(VarBinding::AdoptedNode { alias, id_col, .. })
        | Some(VarBinding::AdoptedEdge { alias, id_col, .. }) => Ok(qual(alias, id_col)),
        Some(VarBinding::Path {
            nodes_expr,
            rels_expr,
            null_guard,
            ..
        }) => {
            let obj = fn_call(
                "json_object",
                vec![
                    lit_text("nodes"),
                    fn_call("json", vec![nodes_expr.clone()]),
                    lit_text("relationships"),
                    fn_call("json", vec![rels_expr.clone()]),
                ],
            );
            Ok(match null_guard {
                Some(guard) => Box::new(ast::Expr::Case {
                    base: None,
                    when_then_pairs: vec![(guard.clone(), lit_null())],
                    else_expr: Some(obj),
                }),
                None => obj,
            })
        }
        Some(VarBinding::Scalar { expr }) => Ok(expr.clone()),
        None => {
            if var.eq_ignore_ascii_case("nan") {
                Ok(scope.cypher_call(
                    FUNC_CYPHER_SPECIAL_FLOAT,
                    "cypher_special_float",
                    vec![lit_text("nan")],
                ))
            } else if var.eq_ignore_ascii_case("inf") || var.eq_ignore_ascii_case("infinity") {
                Ok(scope.cypher_call(
                    FUNC_CYPHER_SPECIAL_FLOAT,
                    "cypher_special_float",
                    vec![lit_text("inf")],
                ))
            } else {
                Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!("UndefinedVariable: variable `{var}` is not defined"),
                ))
            }
        }
    }
}

pub(super) fn lower_property(
    entity: &Expression,
    prop: &str,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    if let Expression::Variable(var) = entity {
        match scope.vars.get(var) {
            Some(VarBinding::OwnedNode {
                alias, props_col, ..
            })
            | Some(VarBinding::OwnedEdge {
                alias, props_col, ..
            }) => {
                // Uses core/json in-place JSONB path lookup and renders array/object
                // values as RFC 8259 JSON text instead of raw binary JSONB blobs.
                return Ok(fn_call(
                    "json_extract",
                    vec![qual(alias, props_col), json_path_literal(prop)],
                ));
            }
            Some(VarBinding::AdoptedNode { alias, .. })
            | Some(VarBinding::AdoptedEdge { alias, .. }) => {
                // Direct SQLite column reference: enables native index seeks.
                return Ok(qual(alias, prop));
            }
            _ => {}
        }
    }
    let base = lower_expr(entity, scope)?;
    let fallback = scope.cypher_call(
        FUNC_CYPHER_PROP_GET,
        "cypher_prop_get",
        vec![base.clone(), lit_text(prop)],
    );
    if let Some(graph) = scope.graph {
        if graph.owned && !matches!(entity, Expression::Literal(_)) {
            let nodes_tbl = graph.owned_nodes_table();
            let edges_tbl = graph.owned_edges_table();
            let path_lit = json_path_literal(prop);
            let node_prop_sel = crate::lower::ast_builder::select_from_one(
                None,
                crate::lower::ast_builder::one_select(
                    false,
                    vec![crate::lower::ast_builder::result_col(
                        fn_call("json_extract", vec![qual("_pn", "props"), path_lit.clone()]),
                        None,
                    )],
                    Some(ast::FromClause {
                        select: crate::lower::ast_builder::table_ref(&nodes_tbl, Some("_pn")),
                        joins: Vec::new(),
                    }),
                    Some(crate::lower::ast_builder::bin(
                        qual("_pn", "id"),
                        ast::Operator::Equals,
                        base.clone(),
                    )),
                    None,
                ),
                Vec::new(),
                None,
            );
            let edge_prop_sel = crate::lower::ast_builder::select_from_one(
                None,
                crate::lower::ast_builder::one_select(
                    false,
                    vec![crate::lower::ast_builder::result_col(
                        fn_call("json_extract", vec![qual("_pe", "props"), path_lit]),
                        None,
                    )],
                    Some(ast::FromClause {
                        select: crate::lower::ast_builder::table_ref(&edges_tbl, Some("_pe")),
                        joins: Vec::new(),
                    }),
                    Some(crate::lower::ast_builder::bin(
                        qual("_pe", "id"),
                        ast::Operator::Equals,
                        base.clone(),
                    )),
                    None,
                ),
                Vec::new(),
                None,
            );
            let node_exists =
                crate::lower::ast_builder::exists(crate::lower::ast_builder::select_from_one(
                    None,
                    crate::lower::ast_builder::one_select(
                        false,
                        vec![crate::lower::ast_builder::result_col(lit_int(1), None)],
                        Some(ast::FromClause {
                            select: crate::lower::ast_builder::table_ref(&nodes_tbl, Some("_pne")),
                            joins: Vec::new(),
                        }),
                        Some(crate::lower::ast_builder::bin(
                            qual("_pne", "id"),
                            ast::Operator::Equals,
                            base.clone(),
                        )),
                        None,
                    ),
                    Vec::new(),
                    None,
                ));
            let edge_exists =
                crate::lower::ast_builder::exists(crate::lower::ast_builder::select_from_one(
                    None,
                    crate::lower::ast_builder::one_select(
                        false,
                        vec![crate::lower::ast_builder::result_col(lit_int(1), None)],
                        Some(ast::FromClause {
                            select: crate::lower::ast_builder::table_ref(&edges_tbl, Some("_pee")),
                            joins: Vec::new(),
                        }),
                        Some(crate::lower::ast_builder::bin(
                            qual("_pee", "id"),
                            ast::Operator::Equals,
                            base.clone(),
                        )),
                        None,
                    ),
                    Vec::new(),
                    None,
                ));
            let is_int = crate::lower::ast_builder::bin(
                fn_call("typeof", vec![base]),
                ast::Operator::Equals,
                lit_text("integer"),
            );
            return Ok(Box::new(ast::Expr::Case {
                base: None,
                when_then_pairs: vec![
                    (
                        crate::lower::ast_builder::bin(
                            is_int.clone(),
                            ast::Operator::And,
                            node_exists,
                        ),
                        crate::lower::ast_builder::subquery(node_prop_sel),
                    ),
                    (
                        crate::lower::ast_builder::bin(is_int, ast::Operator::And, edge_exists),
                        crate::lower::ast_builder::subquery(edge_prop_sel),
                    ),
                ],
                else_expr: Some(fallback),
            }));
        }
    }
    Ok(fallback)
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast::Expr::FunctionCall takes Vec<Box<Expr>>"
)]
pub(super) fn lower_args(
    args: &[Spanned<Expression>],
    scope: &mut ExprScope<'_>,
) -> Result<Vec<Box<ast::Expr>>> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        out.push(lower_expr(&arg.value, scope)?);
    }
    Ok(out)
}

pub(super) fn restore_var(scope: &mut ExprScope<'_>, var: &str, prev: Option<VarBinding>) {
    match prev {
        Some(old) => {
            scope.vars.insert(var.to_owned(), old);
        }
        None => {
            scope.vars.remove(var);
        }
    }
}

pub(super) fn lower_json_operand(
    expr: &Expression,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    if let Expression::Variable(var) = expr {
        if let Some(
            VarBinding::OwnedNode {
                alias, props_col, ..
            }
            | VarBinding::OwnedEdge {
                alias, props_col, ..
            },
        ) = scope.vars.get(var)
        {
            return Ok(fn_call("json", vec![qual(alias, props_col)]));
        }
    }
    lower_expr(expr, scope)
}

pub(super) fn safe_json_array_expr(expr: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(is_json_array_expr(expr.clone()), expr)],
        else_expr: Some(lit_text("[]")),
    })
}

/// Checks whether `expr` is a valid JSON text (flag 1) or JSONB blob (flag 8)
/// representing a JSON array. Uses a guarded `CASE` so `json_type()` is never
/// evaluated on non-JSON strings (which would raise `malformed JSON`).
pub(super) fn is_json_array_expr(expr: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(
            fn_call("json_valid", vec![expr.clone(), lit_int(9)]),
            bin(
                fn_call("json_type", vec![expr]),
                ast::Operator::Equals,
                lit_text("array"),
            ),
        )],
        else_expr: Some(lit_int(0)),
    })
}

pub(super) fn expr_uses_var_in_numeric_op(expr: &Expression, var: &str) -> bool {
    match expr {
        Expression::Binary {
            left,
            operator:
                BinaryOperator::Subtract
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Modulo
                | BinaryOperator::Power,
            right,
        } => {
            matches!(&left.value, Expression::Variable(v) if v == var)
                || matches!(&right.value, Expression::Variable(v) if v == var)
                || expr_uses_var_in_numeric_op(&left.value, var)
                || expr_uses_var_in_numeric_op(&right.value, var)
        }
        Expression::Binary { left, right, .. } => {
            expr_uses_var_in_numeric_op(&left.value, var)
                || expr_uses_var_in_numeric_op(&right.value, var)
        }
        Expression::Unary { operand, .. } => expr_uses_var_in_numeric_op(&operand.value, var),
        _ => false,
    }
}

pub(super) fn validate_boolean_operand(expr: &Expression) -> Result<()> {
    match expr {
        Expression::Literal(Literal::Integer(_) | Literal::Real(_) | Literal::Text(_))
        | Expression::List(_)
        | Expression::Map(_) => Err(Error::cypher(
            crate::error::STATUS_SYNTAX_ERROR,
            "InvalidArgumentType: boolean operator requires boolean or null operands",
        )),
        _ => Ok(()),
    }
}

pub(super) fn is_definitely_numeric(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Literal(Literal::Integer(_) | Literal::Real(_))
    )
}

pub(super) fn is_container_expr(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::List(_)
            | Expression::Map(_)
            | Expression::ListComprehension { .. }
            | Expression::Slice { .. }
    )
}
