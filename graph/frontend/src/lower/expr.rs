//! Direct Cypher `Expression` -> `turso_ast::Expr` compiler.

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{
    BinaryOperator, Expression, Literal, Pattern, PatternElement, QuantifierKind, Spanned,
    UnaryOperator,
};

use crate::error::{Error, Result};
use crate::functions::{
    FUNC_CYPHER_ADD, FUNC_CYPHER_CAST, FUNC_CYPHER_CAST_LIST, FUNC_CYPHER_COMPARE,
    FUNC_CYPHER_CONCAT, FUNC_CYPHER_DIV, FUNC_CYPHER_EQUALS, FUNC_CYPHER_INDEX,
    FUNC_CYPHER_IS_EMPTY, FUNC_CYPHER_JSON_OP, FUNC_CYPHER_PROP_GET, FUNC_CYPHER_RANGE,
    FUNC_CYPHER_REGEX_MATCH, FUNC_CYPHER_REVERSE, FUNC_CYPHER_SUB, FUNC_DATETIME_ADD_DURATION,
    FUNC_DATETIME_SUB_DURATION, FUNC_DURATION_BETWEEN, FUNC_DURATION_MAKE, FUNC_DURATION_PARSE,
    FUNC_SPLIT, FUNC_TEMPORAL_MAKE, FUNC_TEMPORAL_NOW, FUNC_TEMPORAL_PARSE, FUNC_TEMPORAL_TRUNCATE,
};
use crate::lower::ast_builder::{
    and_all, bin, cte, exists, fn_call, fn_call_star, fn_call_with_distinct, id, is_not_null,
    is_null, json_path_literal, lit_bool, lit_int, lit_null, lit_real, lit_text, one_select,
    or_all, param_named, qual, result_col, select_from_one, sorted_col, subquery, table_call,
    table_ref, unary,
};
use crate::lower::LowerOptions;
use crate::schema_init::owned_labels_table;
use crate::schema_state::RegisteredGraph;

/// How a bound Cypher variable is represented in the active SQL `FROM` scope.
#[derive(Debug, Clone)]
pub(crate) enum VarBinding {
    /// Owned node row in `__turso_internal_g_n{id}` (or carried through a `WITH` CTE).
    OwnedNode {
        alias: String,
        id_col: String,
        labels_col: String,
        props_col: String,
        graph_id: i64,
    },
    /// Owned edge row in `__turso_internal_g_e{id}` (or carried through a `WITH` CTE).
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
    pub(crate) fn owned_node_table(alias: String, graph_id: i64) -> Self {
        Self::OwnedNode {
            alias,
            id_col: "id".to_owned(),
            labels_col: "labels".to_owned(),
            props_col: "props".to_owned(),
            graph_id,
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
        Expression::PatternPredicate { path } => {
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
        Expression::PatternSubquery { count: false, .. } => turso_graph_ir::ValueType::Boolean,
        Expression::PatternSubquery { count: true, .. } => turso_graph_ir::ValueType::Integer,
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
                "count" | "sum" | "avg" | "min" | "max" | "collect" | "stdev" | "stdevp"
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

fn lower_variable(var: &str, scope: &ExprScope<'_>) -> Result<Box<ast::Expr>> {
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
        None => Ok(id(var)),
    }
}

fn lower_property(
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
    Ok(scope.cypher_call(
        FUNC_CYPHER_PROP_GET,
        "cypher_prop_get",
        vec![base, lit_text(prop)],
    ))
}

fn lower_index(
    base: &Expression,
    index: &Expression,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let base_expr = lower_json_operand(base, scope)?;
    let idx_expr = lower_expr(index, scope)?;
    Ok(scope.cypher_call(FUNC_CYPHER_INDEX, "cypher_index", vec![base_expr, idx_expr]))
}

fn lower_slice(
    base: &Expression,
    from: Option<&Spanned<Expression>>,
    to: Option<&Spanned<Expression>>,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let base_expr = lower_expr(base, scope)?;
    let alias = scope.fresh_alias("sl");
    let len_expr = fn_call("json_array_length", vec![base_expr.clone()]);

    let mut preds = Vec::new();
    if let Some(f) = from {
        let f_expr = lower_expr(&f.value, scope)?;
        let norm_from = Box::new(ast::Expr::Case {
            base: None,
            when_then_pairs: vec![(
                bin(f_expr.clone(), ast::Operator::Less, lit_int(0)),
                bin(len_expr.clone(), ast::Operator::Add, f_expr.clone()),
            )],
            else_expr: Some(f_expr),
        });
        preds.push(bin(
            qual(&alias, "key"),
            ast::Operator::GreaterEquals,
            norm_from,
        ));
    }
    if let Some(t) = to {
        let t_expr = lower_expr(&t.value, scope)?;
        let norm_to = Box::new(ast::Expr::Case {
            base: None,
            when_then_pairs: vec![(
                bin(t_expr.clone(), ast::Operator::Less, lit_int(0)),
                bin(len_expr, ast::Operator::Add, t_expr.clone()),
            )],
            else_expr: Some(t_expr),
        });
        preds.push(bin(qual(&alias, "key"), ast::Operator::Less, norm_to));
    }

    let safe_base = safe_json_array_expr(base_expr.clone());
    let sel = select_from_one(
        None,
        one_select(
            false,
            vec![result_col(
                fn_call(
                    "coalesce",
                    vec![
                        fn_call("json_group_array", vec![qual(&alias, "value")]),
                        lit_text("[]"),
                    ],
                ),
                None,
            )],
            Some(ast::FromClause {
                select: table_call("json_each", vec![safe_base], Some(&alias)),
                joins: Vec::new(),
            }),
            and_all(preds),
            None,
        ),
        Vec::new(),
        None,
    );
    Ok(Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(is_json_array_expr(base_expr), subquery(sel))],
        else_expr: Some(lit_null()),
    }))
}

fn lower_list_comprehension(
    var: &str,
    list: &Expression,
    predicate: Option<&Spanned<Expression>>,
    map: Option<&Spanned<Expression>>,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let list_expr = lower_expr(list, scope)?;
    let alias = scope.fresh_alias("lc");
    let prev = scope.vars.insert(
        var.to_owned(),
        VarBinding::Scalar {
            expr: qual(&alias, "value"),
        },
    );
    let pred_expr = predicate.map(|p| lower_expr(&p.value, scope)).transpose()?;
    let map_expr = match map {
        Some(m) => lower_expr(&m.value, scope)?,
        None => qual(&alias, "value"),
    };
    restore_var(scope, var, prev);

    let safe_list = safe_json_array_expr(list_expr.clone());
    let sel = select_from_one(
        None,
        one_select(
            false,
            vec![result_col(
                fn_call(
                    "coalesce",
                    vec![fn_call("json_group_array", vec![map_expr]), lit_text("[]")],
                ),
                None,
            )],
            Some(ast::FromClause {
                select: table_call("json_each", vec![safe_list], Some(&alias)),
                joins: Vec::new(),
            }),
            pred_expr,
            None,
        ),
        Vec::new(),
        None,
    );
    Ok(Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(is_json_array_expr(list_expr), subquery(sel))],
        else_expr: Some(lit_null()),
    }))
}

fn lower_reduce(
    acc_var: &str,
    initial: &Expression,
    item_var: &str,
    list: &Expression,
    step: &Expression,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let init_expr = lower_expr(initial, scope)?;
    let list_expr = lower_expr(list, scope)?;
    let cte_name = scope.fresh_alias("red");
    let rec_alias = scope.fresh_alias("rr");

    let item_path = bin(
        bin(
            lit_text("$["),
            ast::Operator::Concat,
            qual(&rec_alias, "idx"),
        ),
        ast::Operator::Concat,
        lit_text("]"),
    );
    let item_expr = fn_call("json_extract", vec![list_expr.clone(), item_path]);

    let prev_acc = scope.vars.insert(
        acc_var.to_owned(),
        VarBinding::Scalar {
            expr: qual(&rec_alias, "acc"),
        },
    );
    let prev_item = scope
        .vars
        .insert(item_var.to_owned(), VarBinding::Scalar { expr: item_expr });
    let step_expr = lower_expr(step, scope)?;
    restore_var(scope, item_var, prev_item);
    restore_var(scope, acc_var, prev_acc);

    let base_sel = one_select(
        false,
        vec![
            result_col(lit_int(0), Some("idx")),
            result_col(init_expr, Some("acc")),
        ],
        None,
        None,
        None,
    );
    let step_sel = one_select(
        false,
        vec![
            result_col(
                bin(qual(&rec_alias, "idx"), ast::Operator::Add, lit_int(1)),
                None,
            ),
            result_col(step_expr, None),
        ],
        Some(ast::FromClause {
            select: table_ref(&cte_name, Some(&rec_alias)),
            joins: Vec::new(),
        }),
        Some(bin(
            qual(&rec_alias, "idx"),
            ast::Operator::Less,
            fn_call("json_array_length", vec![list_expr.clone()]),
        )),
        None,
    );
    let cte_sel = ast::Select {
        with: None,
        body: ast::SelectBody {
            select: base_sel,
            compounds: vec![ast::CompoundSelect {
                operator: ast::CompoundOperator::UnionAll,
                select: step_sel,
            }],
        },
        order_by: Vec::new(),
        limit: None,
    };

    let outer = select_from_one(
        Some(ast::With {
            recursive: true,
            ctes: vec![cte(&cte_name, &["idx", "acc"], cte_sel)],
        }),
        one_select(
            false,
            vec![result_col(id("acc"), None)],
            Some(ast::FromClause {
                select: table_ref(&cte_name, None),
                joins: Vec::new(),
            }),
            None,
            None,
        ),
        vec![sorted_col(id("idx"), true)],
        Some(ast::Limit {
            expr: lit_int(1),
            offset: None,
        }),
    );

    Ok(Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(is_null(list_expr), lit_null())],
        else_expr: Some(subquery(outer)),
    }))
}

fn lower_binary(
    left: &Expression,
    op: BinaryOperator,
    right: &Expression,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    match op {
        BinaryOperator::Or => {
            validate_boolean_operand(left)?;
            validate_boolean_operand(right)?;
            Ok(bin(
                lower_expr(left, scope)?,
                ast::Operator::Or,
                lower_expr(right, scope)?,
            ))
        }
        BinaryOperator::And => {
            validate_boolean_operand(left)?;
            validate_boolean_operand(right)?;
            Ok(bin(
                lower_expr(left, scope)?,
                ast::Operator::And,
                lower_expr(right, scope)?,
            ))
        }
        BinaryOperator::Xor => {
            validate_boolean_operand(left)?;
            validate_boolean_operand(right)?;
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(bin(
                bin(l.clone(), ast::Operator::Or, r.clone()),
                ast::Operator::And,
                unary(ast::UnaryOperator::Not, bin(l, ast::Operator::And, r)),
            ))
        }
        BinaryOperator::Equal => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if is_container_expr(left) || is_container_expr(right) {
                Ok(scope.cypher_call(FUNC_CYPHER_EQUALS, "cypher_equals", vec![l, r]))
            } else {
                Ok(bin(l, ast::Operator::Equals, r))
            }
        }
        BinaryOperator::NotEqual => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if is_container_expr(left) || is_container_expr(right) {
                Ok(unary(
                    ast::UnaryOperator::Not,
                    scope.cypher_call(FUNC_CYPHER_EQUALS, "cypher_equals", vec![l, r]),
                ))
            } else {
                Ok(bin(l, ast::Operator::NotEquals, r))
            }
        }
        BinaryOperator::Less
        | BinaryOperator::LessOrEqual
        | BinaryOperator::Greater
        | BinaryOperator::GreaterOrEqual => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if matches!(left, Expression::List(_) | Expression::Map(_))
                || matches!(right, Expression::List(_) | Expression::Map(_))
            {
                let op_txt = match op {
                    BinaryOperator::Less => "<",
                    BinaryOperator::LessOrEqual => "<=",
                    BinaryOperator::Greater => ">",
                    BinaryOperator::GreaterOrEqual => ">=",
                    _ => unreachable!(),
                };
                Ok(scope.cypher_call(
                    FUNC_CYPHER_COMPARE,
                    "cypher_compare",
                    vec![lit_text(op_txt), l, r],
                ))
            } else {
                let sql_op = match op {
                    BinaryOperator::Less => ast::Operator::Less,
                    BinaryOperator::LessOrEqual => ast::Operator::LessEquals,
                    BinaryOperator::Greater => ast::Operator::Greater,
                    BinaryOperator::GreaterOrEqual => ast::Operator::GreaterEquals,
                    _ => unreachable!(),
                };
                Ok(bin(l, sql_op, r))
            }
        }
        BinaryOperator::Add => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if is_definitely_numeric(left) && is_definitely_numeric(right) {
                Ok(bin(l, ast::Operator::Add, r))
            } else {
                Ok(scope.cypher_call(FUNC_CYPHER_ADD, "cypher_add", vec![l, r]))
            }
        }
        BinaryOperator::Subtract => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if is_definitely_numeric(left) && is_definitely_numeric(right) {
                Ok(bin(l, ast::Operator::Subtract, r))
            } else {
                Ok(scope.cypher_call(FUNC_CYPHER_SUB, "cypher_sub", vec![l, r]))
            }
        }
        BinaryOperator::Multiply => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::Multiply,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::Divide => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_DIV, "cypher_div", vec![l, r]))
        }
        BinaryOperator::Modulo => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::Modulus,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::Power => Ok(fn_call(
            "pow",
            vec![lower_expr(left, scope)?, lower_expr(right, scope)?],
        )),
        BinaryOperator::Concat => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_CONCAT, "cypher_concat", vec![l, r]))
        }
        BinaryOperator::StartsWith => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(bin(
                fn_call(
                    "substr",
                    vec![l, lit_int(1), fn_call("length", vec![r.clone()])],
                ),
                ast::Operator::Equals,
                r,
            ))
        }
        BinaryOperator::EndsWith => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            let len_l = fn_call("length", vec![l.clone()]);
            let len_r = fn_call("length", vec![r.clone()]);
            let start = bin(
                bin(len_l, ast::Operator::Subtract, len_r),
                ast::Operator::Add,
                lit_int(1),
            );
            Ok(bin(
                fn_call("substr", vec![l, start]),
                ast::Operator::Equals,
                r,
            ))
        }
        BinaryOperator::Contains => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(bin(
                fn_call("instr", vec![l, r]),
                ast::Operator::Greater,
                lit_int(0),
            ))
        }
        BinaryOperator::RegexMatch => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_REGEX_MATCH, "cypher_regex_match", vec![l, r]))
        }
        BinaryOperator::In => {
            let l = lower_expr(left, scope)?;
            if let Expression::List(items) = right {
                let mut rhs = Vec::with_capacity(items.len());
                for item in items {
                    rhs.push(lower_expr(&item.value, scope)?);
                }
                return Ok(Box::new(ast::Expr::InList {
                    lhs: l,
                    not: false,
                    rhs,
                }));
            }
            let r = lower_expr(right, scope)?;
            let safe_r = safe_json_array_expr(r.clone());
            let in_alias = scope.fresh_alias("in");
            let sub = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(lit_int(1), None)],
                    Some(ast::FromClause {
                        select: table_call("json_each", vec![safe_r], Some(&in_alias)),
                        joins: Vec::new(),
                    }),
                    Some(bin(qual(&in_alias, "value"), ast::Operator::Equals, l)),
                    None,
                ),
                Vec::new(),
                None,
            );
            Ok(Box::new(ast::Expr::Case {
                base: None,
                when_then_pairs: vec![(is_json_array_expr(r), exists(sub))],
                else_expr: Some(lit_null()),
            }))
        }
        BinaryOperator::JsonGet
        | BinaryOperator::JsonGetText
        | BinaryOperator::JsonPath
        | BinaryOperator::JsonPathText
        | BinaryOperator::JsonExists
        | BinaryOperator::JsonExistsAny
        | BinaryOperator::JsonExistsAll
        | BinaryOperator::JsonContains
        | BinaryOperator::JsonContainedBy => {
            let op_str = match op {
                BinaryOperator::JsonGet => "->",
                BinaryOperator::JsonGetText => "->>",
                BinaryOperator::JsonPath => "#>",
                BinaryOperator::JsonPathText => "#>>",
                BinaryOperator::JsonExists => "?",
                BinaryOperator::JsonExistsAny => "?|",
                BinaryOperator::JsonExistsAll => "?&",
                BinaryOperator::JsonContains => "@>",
                BinaryOperator::JsonContainedBy => "<@",
                _ => unreachable!(),
            };
            let lhs = lower_json_operand(left, scope)?;
            let rhs = lower_json_operand(right, scope)?;
            Ok(scope.cypher_call(
                FUNC_CYPHER_JSON_OP,
                "cypher_json_op",
                vec![lit_text(op_str), lhs, rhs],
            ))
        }
        other => Err(Error::not_supported(format!(
            "binary operator `{other:?}` not yet supported in direct AST compiler"
        ))),
    }
}

fn lower_has_labels(
    operand: &Expression,
    labels: &[Spanned<String>],
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    if labels.is_empty() {
        return Ok(lit_bool(true));
    }
    if let Expression::Variable(var) = operand {
        match scope.vars.get(var).cloned() {
            Some(VarBinding::OwnedNode {
                alias,
                id_col,
                graph_id,
                ..
            }) => {
                let lbl_table = owned_labels_table(graph_id);
                let mut checks = Vec::with_capacity(labels.len());
                for lbl in labels {
                    let hl_alias = scope.fresh_alias("hl");
                    let sub = select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(lit_int(1), None)],
                            Some(ast::FromClause {
                                select: table_ref(&lbl_table, Some(&hl_alias)),
                                joins: Vec::new(),
                            }),
                            Some(bin(
                                bin(
                                    qual(&hl_alias, "label"),
                                    ast::Operator::Equals,
                                    lit_text(&lbl.value),
                                ),
                                ast::Operator::And,
                                bin(
                                    qual(&hl_alias, "nid"),
                                    ast::Operator::Equals,
                                    qual(&alias, &id_col),
                                ),
                            )),
                            None,
                        ),
                        Vec::new(),
                        None,
                    );
                    checks.push(exists(sub));
                }
                return Ok(and_all(checks).unwrap_or_else(|| lit_bool(true)));
            }
            Some(VarBinding::AdoptedNode { source_name, .. }) => {
                let matches_all = labels
                    .iter()
                    .all(|l| l.value.eq_ignore_ascii_case(&source_name));
                return Ok(lit_bool(matches_all));
            }
            _ => {}
        }
    }
    Err(Error::not_supported(
        "label predicate requires a bound node variable",
    ))
}

fn lower_function(
    fn_name: &str,
    arguments: &[Spanned<Expression>],
    distinct: bool,
    star: bool,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let lc = fn_name.to_ascii_lowercase();
    if star && lc == "count" {
        return Ok(fn_call_star("count"));
    }
    match lc.as_str() {
        "id" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("id() requires 1 argument"))?;
            lower_expr(&arg.value, scope)
        }
        "labels" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("labels() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedNode {
                        alias, labels_col, ..
                    }) => {
                        return Ok(fn_call("json", vec![qual(alias, labels_col)]));
                    }
                    Some(VarBinding::AdoptedNode { source_name, .. }) => {
                        return Ok(fn_call("json_array", vec![lit_text(source_name)]));
                    }
                    _ => {}
                }
            }
            Err(Error::not_supported(
                "labels() requires a bound node variable",
            ))
        }
        "type" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("type() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedEdge {
                        alias, type_col, ..
                    }) => {
                        return Ok(qual(alias, type_col));
                    }
                    Some(VarBinding::AdoptedEdge { source_name, .. }) => {
                        return Ok(lit_text(source_name));
                    }
                    _ => {}
                }
            }
            Err(Error::not_supported(
                "type() requires a bound relationship variable",
            ))
        }
        "startnode" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("startNode() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedEdge { alias, src_col, .. }) => {
                        return Ok(qual(alias, src_col));
                    }
                    Some(VarBinding::AdoptedEdge {
                        alias, start_col, ..
                    }) => {
                        return Ok(qual(alias, start_col));
                    }
                    _ => {}
                }
            }
            Err(Error::not_supported(
                "startNode() requires a bound relationship variable",
            ))
        }
        "endnode" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("endNode() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedEdge { alias, dst_col, .. }) => {
                        return Ok(qual(alias, dst_col));
                    }
                    Some(VarBinding::AdoptedEdge { alias, end_col, .. }) => {
                        return Ok(qual(alias, end_col));
                    }
                    _ => {}
                }
            }
            Err(Error::not_supported(
                "endNode() requires a bound relationship variable",
            ))
        }
        "properties" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("properties() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedNode {
                        alias, props_col, ..
                    })
                    | Some(VarBinding::OwnedEdge {
                        alias, props_col, ..
                    }) => {
                        return Ok(fn_call("json", vec![qual(alias, props_col)]));
                    }
                    _ => {}
                }
            }
            lower_expr(&arg.value, scope)
        }
        "keys" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("keys() requires 1 argument"))?;
            let json_expr = if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedNode {
                        alias, props_col, ..
                    })
                    | Some(VarBinding::OwnedEdge {
                        alias, props_col, ..
                    }) => fn_call("json", vec![qual(alias, props_col)]),
                    _ => lower_expr(&arg.value, scope)?,
                }
            } else {
                lower_expr(&arg.value, scope)?
            };
            let alias = scope.fresh_alias("k");
            let sel = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(
                        fn_call(
                            "coalesce",
                            vec![
                                fn_call("json_group_array", vec![qual(&alias, "key")]),
                                lit_text("[]"),
                            ],
                        ),
                        None,
                    )],
                    Some(ast::FromClause {
                        select: table_call("json_each", vec![json_expr.clone()], Some(&alias)),
                        joins: Vec::new(),
                    }),
                    None,
                    None,
                ),
                Vec::new(),
                None,
            );
            Ok(Box::new(ast::Expr::Case {
                base: None,
                when_then_pairs: vec![(is_null(json_expr), lit_null())],
                else_expr: Some(subquery(sel)),
            }))
        }
        "collect" => {
            let lowered = lower_args(arguments, scope)?;
            let filter_clause = lowered.first().map(|arg| is_not_null(arg.clone()));
            let agg = Box::new(ast::Expr::FunctionCall {
                name: crate::lower::ast_builder::name("json_group_array"),
                distinctness: distinct.then_some(ast::Distinctness::Distinct),
                args: lowered,
                order_by: Vec::new(),
                within_group: Vec::new(),
                filter_over: ast::FunctionTail {
                    filter_clause,
                    over_clause: None,
                },
                schema_expr: ast::SchemaExprCall(None),
            });
            Ok(fn_call("coalesce", vec![agg, lit_text("[]")]))
        }
        "range" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_RANGE, "cypher_range", args))
        }
        "reverse" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_REVERSE, "cypher_reverse", args))
        }
        "tail" => {
            let mut args = lower_args(arguments, scope)?;
            let list = args
                .pop()
                .ok_or_else(|| Error::catalog("tail() requires 1 argument"))?;
            let alias = scope.fresh_alias("tl");
            let sel = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(
                        fn_call(
                            "coalesce",
                            vec![
                                fn_call("json_group_array", vec![qual(&alias, "value")]),
                                lit_text("[]"),
                            ],
                        ),
                        None,
                    )],
                    Some(ast::FromClause {
                        select: table_call("json_each", vec![list.clone()], Some(&alias)),
                        joins: Vec::new(),
                    }),
                    Some(bin(
                        qual(&alias, "key"),
                        ast::Operator::GreaterEquals,
                        lit_int(1),
                    )),
                    None,
                ),
                Vec::new(),
                None,
            );
            Ok(Box::new(ast::Expr::Case {
                base: None,
                when_then_pairs: vec![(is_null(list), lit_null())],
                else_expr: Some(subquery(sel)),
            }))
        }
        "tolower" | "lower" => Ok(fn_call("lower", lower_args(arguments, scope)?)),
        "toupper" | "upper" => Ok(fn_call("upper", lower_args(arguments, scope)?)),
        "ltrim" => Ok(fn_call("ltrim", lower_args(arguments, scope)?)),
        "rtrim" => Ok(fn_call("rtrim", lower_args(arguments, scope)?)),
        "trim" => Ok(fn_call("trim", lower_args(arguments, scope)?)),
        "replace" => Ok(fn_call("replace", lower_args(arguments, scope)?)),
        "coalesce" => Ok(fn_call("coalesce", lower_args(arguments, scope)?)),
        "left" => {
            let args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog("left() requires 2 arguments"));
            }
            Ok(fn_call(
                "substr",
                vec![args[0].clone(), lit_int(1), args[1].clone()],
            ))
        }
        "right" => {
            let args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog("right() requires 2 arguments"));
            }
            let start = fn_call(
                "max",
                vec![
                    lit_int(1),
                    bin(
                        bin(
                            fn_call("length", vec![args[0].clone()]),
                            ast::Operator::Subtract,
                            args[1].clone(),
                        ),
                        ast::Operator::Add,
                        lit_int(1),
                    ),
                ],
            );
            Ok(fn_call("substr", vec![args[0].clone(), start]))
        }
        "substring" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() >= 2 {
                // Cypher substring is 0-based; SQLite substr is 1-based.
                args[1] = bin(args[1].clone(), ast::Operator::Add, lit_int(1));
            }
            Ok(fn_call("substr", args))
        }
        "size" => {
            if let Some(first_arg) = arguments.first() {
                match &first_arg.value {
                    Expression::Variable(v)
                        if matches!(scope.vars.get(v), Some(VarBinding::Path { .. })) =>
                    {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            "InvalidArgumentType: size() cannot be applied to a path; use length()",
                        ));
                    }
                    Expression::PatternPredicate { .. } => {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            "InvalidArgumentType: size() cannot be applied to a pattern predicate",
                        ));
                    }
                    _ => {}
                }
            }
            let args = lower_args(arguments, scope)?;
            let arg = args
                .into_iter()
                .next()
                .ok_or_else(|| Error::catalog("size() requires 1 argument"))?;
            Ok(Box::new(ast::Expr::Case {
                base: None,
                when_then_pairs: vec![(
                    is_json_array_expr(arg.clone()),
                    fn_call("json_array_length", vec![arg.clone()]),
                )],
                else_expr: Some(fn_call("length", vec![arg])),
            }))
        }
        "head" => {
            let mut args = lower_args(arguments, scope)?;
            let list = args
                .pop()
                .ok_or_else(|| Error::catalog("head() requires 1 argument"))?;
            Ok(fn_call("json_extract", vec![list, lit_text("$[0]")]))
        }
        "last" => {
            let mut args = lower_args(arguments, scope)?;
            let list = args
                .pop()
                .ok_or_else(|| Error::catalog("last() requires 1 argument"))?;
            Ok(fn_call("json_extract", vec![list, lit_text("$[#-1]")]))
        }
        "split" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_SPLIT, "split", args))
        }
        "isempty" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_IS_EMPTY, "cypher_is_empty", args))
        }
        "tointegerlist" | "tofloatlist" | "tostringlist" | "tobooleanlist" => {
            let mut args = vec![lit_text(&lc)];
            args.extend(lower_args(arguments, scope)?);
            Ok(scope.cypher_call(FUNC_CYPHER_CAST_LIST, "cypher_cast_list", args))
        }
        "exists" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("exists() requires 1 argument"))?;
            match &arg.value {
                Expression::PatternPredicate { .. } | Expression::PatternSubquery { .. } => {
                    lower_expr(&arg.value, scope)
                }
                _ => Ok(is_not_null(lower_expr(&arg.value, scope)?)),
            }
        }
        "label" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("label() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedNode {
                        alias, labels_col, ..
                    }) => {
                        return Ok(fn_call(
                            "json_extract",
                            vec![qual(alias, labels_col), lit_text("$[0]")],
                        ));
                    }
                    Some(VarBinding::AdoptedNode { source_name, .. }) => {
                        return Ok(lit_text(source_name));
                    }
                    Some(VarBinding::OwnedEdge {
                        alias, type_col, ..
                    }) => {
                        return Ok(qual(alias, type_col));
                    }
                    Some(VarBinding::AdoptedEdge { source_name, .. }) => {
                        return Ok(lit_text(source_name));
                    }
                    _ => {}
                }
            }
            lower_expr(&arg.value, scope)
        }
        "start_id" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("start_id() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedEdge { alias, src_col, .. }) => {
                        return Ok(qual(alias, src_col));
                    }
                    Some(VarBinding::AdoptedEdge {
                        alias, start_col, ..
                    }) => {
                        return Ok(qual(alias, start_col));
                    }
                    _ => {}
                }
            }
            Ok(lit_null())
        }
        "end_id" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("end_id() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedEdge { alias, dst_col, .. }) => {
                        return Ok(qual(alias, dst_col));
                    }
                    Some(VarBinding::AdoptedEdge { alias, end_col, .. }) => {
                        return Ok(qual(alias, end_col));
                    }
                    _ => {}
                }
            }
            Ok(lit_null())
        }
        "date.statement"
        | "date.transaction"
        | "date.realtime"
        | "time.statement"
        | "time.transaction"
        | "time.realtime"
        | "localtime.statement"
        | "localtime.transaction"
        | "localtime.realtime"
        | "datetime.statement"
        | "datetime.transaction"
        | "datetime.realtime"
        | "localdatetime.statement"
        | "localdatetime.transaction"
        | "localdatetime.realtime" => {
            let base_kind = lc.split('.').next().unwrap_or("datetime");
            let mut args = vec![lit_text(base_kind)];
            args.extend(lower_args(arguments, scope)?);
            Ok(scope.cypher_call(FUNC_TEMPORAL_NOW, "temporal_now", args))
        }
        "datetime.fromepoch" => {
            let args = lower_args(arguments, scope)?;
            let mut map_args = Vec::new();
            if let Some(secs) = args.first() {
                map_args.push(lit_text("epochSeconds"));
                map_args.push(secs.clone());
            }
            if let Some(nanos) = args.get(1) {
                map_args.push(lit_text("nanosecond"));
                map_args.push(nanos.clone());
            }
            let map_expr = fn_call("json_object", map_args);
            Ok(scope.cypher_call(
                FUNC_TEMPORAL_MAKE,
                "temporal_make",
                vec![lit_text("datetime"), map_expr],
            ))
        }
        "datetime.fromepochmillis" => {
            let args = lower_args(arguments, scope)?;
            let mut map_args = Vec::new();
            if let Some(ms) = args.first() {
                map_args.push(lit_text("epochMillis"));
                map_args.push(ms.clone());
            }
            let map_expr = fn_call("json_object", map_args);
            Ok(scope.cypher_call(
                FUNC_TEMPORAL_MAKE,
                "temporal_make",
                vec![lit_text("datetime"), map_expr],
            ))
        }
        "toboolean" | "tobooleanornull" => {
            let val = lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null);
            let strict = i64::from(lc == "toboolean");
            Ok(scope.cypher_call(
                FUNC_CYPHER_CAST,
                "cypher_cast",
                vec![lit_text("toboolean"), val, lit_int(strict)],
            ))
        }
        "e" => Ok(fn_call("exp", vec![lit_real(1.0)])),
        "rand" => Ok(bin(
            fn_call("abs", vec![fn_call("random", Vec::new())]),
            ast::Operator::Divide,
            lit_real(9_223_372_036_854_775_808.0),
        )),
        "date" | "time" | "localtime" | "datetime" | "localdatetime" => {
            let args = lower_args(arguments, scope)?;
            if args.is_empty() {
                Ok(scope.cypher_call(FUNC_TEMPORAL_NOW, "temporal_now", vec![lit_text(&lc)]))
            } else if matches!(arguments[0].value, Expression::Map(_)) {
                Ok(scope.cypher_call(
                    FUNC_TEMPORAL_MAKE,
                    "temporal_make",
                    vec![lit_text(&lc), args[0].clone()],
                ))
            } else {
                Ok(scope.cypher_call(
                    FUNC_TEMPORAL_PARSE,
                    "temporal_parse",
                    vec![lit_text(&lc), args[0].clone()],
                ))
            }
        }
        "nodes" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("nodes() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                if let Some(VarBinding::Path {
                    nodes_expr,
                    null_guard,
                    ..
                }) = scope.vars.get(var)
                {
                    return Ok(match null_guard {
                        Some(guard) => Box::new(ast::Expr::Case {
                            base: None,
                            when_then_pairs: vec![(guard.clone(), lit_null())],
                            else_expr: Some(nodes_expr.clone()),
                        }),
                        None => nodes_expr.clone(),
                    });
                }
            }
            let p = lower_expr(&arg.value, scope)?;
            Ok(fn_call("json_extract", vec![p, lit_text("$.nodes")]))
        }
        "relationships" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("relationships() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                if let Some(VarBinding::Path {
                    rels_expr,
                    null_guard,
                    ..
                }) = scope.vars.get(var)
                {
                    return Ok(match null_guard {
                        Some(guard) => Box::new(ast::Expr::Case {
                            base: None,
                            when_then_pairs: vec![(guard.clone(), lit_null())],
                            else_expr: Some(rels_expr.clone()),
                        }),
                        None => rels_expr.clone(),
                    });
                }
            }
            let p = lower_expr(&arg.value, scope)?;
            Ok(fn_call(
                "json_extract",
                vec![p, lit_text("$.relationships")],
            ))
        }
        "length" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("length() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                if let Some(VarBinding::Path {
                    hops_expr,
                    null_guard,
                    ..
                }) = scope.vars.get(var)
                {
                    return Ok(match null_guard {
                        Some(guard) => Box::new(ast::Expr::Case {
                            base: None,
                            when_then_pairs: vec![(guard.clone(), lit_null())],
                            else_expr: Some(hops_expr.clone()),
                        }),
                        None => hops_expr.clone(),
                    });
                }
            }
            let v = lower_expr(&arg.value, scope)?;
            Ok(fn_call("length", vec![v]))
        }
        "date.truncate"
        | "time.truncate"
        | "localtime.truncate"
        | "datetime.truncate"
        | "localdatetime.truncate" => {
            let kind = lc.strip_suffix(".truncate").unwrap_or("datetime");
            let mut args = vec![lit_text(kind)];
            args.extend(lower_args(arguments, scope)?);
            Ok(scope.cypher_call(FUNC_TEMPORAL_TRUNCATE, "temporal_truncate", args))
        }
        "duration" => {
            let args = lower_args(arguments, scope)?;
            if arguments
                .first()
                .is_some_and(|a| matches!(a.value, Expression::Map(_)))
            {
                Ok(scope.cypher_call(FUNC_DURATION_MAKE, "duration_make", args))
            } else {
                Ok(scope.cypher_call(FUNC_DURATION_PARSE, "duration_parse", args))
            }
        }
        "duration.between" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_DURATION_BETWEEN, "duration_between", args))
        }
        "duration.inmonths" => {
            let mut args = lower_args(arguments, scope)?;
            args.push(lit_text("months"));
            Ok(scope.cypher_call(FUNC_DURATION_BETWEEN, "duration_between", args))
        }
        "duration.indays" => {
            let mut args = lower_args(arguments, scope)?;
            args.push(lit_text("days"));
            Ok(scope.cypher_call(FUNC_DURATION_BETWEEN, "duration_between", args))
        }
        "duration.inseconds" => {
            let mut args = lower_args(arguments, scope)?;
            args.push(lit_text("seconds"));
            Ok(scope.cypher_call(FUNC_DURATION_BETWEEN, "duration_between", args))
        }
        "datetime_add_duration" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_DATETIME_ADD_DURATION, "datetime_add_duration", args))
        }
        "datetime_sub_duration" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_DATETIME_SUB_DURATION, "datetime_sub_duration", args))
        }
        "tointeger" | "tointegerornull" => {
            let val = lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null);
            let strict = i64::from(lc == "tointeger");
            Ok(scope.cypher_call(
                FUNC_CYPHER_CAST,
                "cypher_cast",
                vec![lit_text("tointeger"), val, lit_int(strict)],
            ))
        }
        "tofloat" | "tofloatornull" => {
            let val = lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null);
            let strict = i64::from(lc == "tofloat");
            Ok(scope.cypher_call(
                FUNC_CYPHER_CAST,
                "cypher_cast",
                vec![lit_text("tofloat"), val, lit_int(strict)],
            ))
        }
        "tostring" | "tostringornull" => {
            let val = lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null);
            let strict = i64::from(lc == "tostring");
            Ok(scope.cypher_call(
                FUNC_CYPHER_CAST,
                "cypher_cast",
                vec![lit_text("tostring"), val, lit_int(strict)],
            ))
        }
        _ => {
            let lowered = lower_args(arguments, scope)?;
            Ok(fn_call_with_distinct(fn_name, lowered, distinct))
        }
    }
}

fn lower_quantifier(
    kind: QuantifierKind,
    var: &str,
    list: &Expression,
    predicate: &Expression,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    if let Expression::List(items) = list {
        let non_numeric_list = !items.is_empty()
            && items.iter().all(|item| {
                matches!(
                    item.value,
                    Expression::Literal(Literal::Text(_) | Literal::Boolean(_))
                )
            });
        if non_numeric_list && expr_uses_var_in_numeric_op(predicate, var) {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                format!(
                    "InvalidArgumentType: arithmetic operator cannot be applied to non-numeric `{var}`"
                ),
            ));
        }
    }
    let list_expr = lower_expr(list, scope)?;
    let q_alias = scope.fresh_alias("q");
    let prev = scope.vars.insert(
        var.to_owned(),
        VarBinding::Scalar {
            expr: qual(&q_alias, "value"),
        },
    );
    let pred_expr = lower_expr(predicate, scope)?;
    restore_var(scope, var, prev);

    let safe_list = safe_json_array_expr(list_expr.clone());
    let from = Some(ast::FromClause {
        select: table_call("json_each", vec![safe_list], Some(&q_alias)),
        joins: Vec::new(),
    });
    let result = match kind {
        QuantifierKind::Any => {
            let sel = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(lit_int(1), None)],
                    from,
                    Some(pred_expr),
                    None,
                ),
                Vec::new(),
                None,
            );
            exists(sel)
        }
        QuantifierKind::None => {
            let sel = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(lit_int(1), None)],
                    from,
                    Some(pred_expr),
                    None,
                ),
                Vec::new(),
                None,
            );
            unary(ast::UnaryOperator::Not, exists(sel))
        }
        QuantifierKind::All => {
            let neg = or_all(vec![
                unary(ast::UnaryOperator::Not, pred_expr.clone()),
                is_null(pred_expr),
            ]);
            let sel = select_from_one(
                None,
                one_select(false, vec![result_col(lit_int(1), None)], from, neg, None),
                Vec::new(),
                None,
            );
            unary(ast::UnaryOperator::Not, exists(sel))
        }
        QuantifierKind::Single => {
            let sel = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(fn_call_star("count"), None)],
                    from,
                    Some(pred_expr),
                    None,
                ),
                Vec::new(),
                None,
            );
            bin(subquery(sel), ast::Operator::Equals, lit_int(1))
        }
    };
    Ok(Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(is_json_array_expr(list_expr), result)],
        else_expr: Some(lit_null()),
    }))
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast::Expr::FunctionCall takes Vec<Box<Expr>>"
)]
fn lower_args(
    args: &[Spanned<Expression>],
    scope: &mut ExprScope<'_>,
) -> Result<Vec<Box<ast::Expr>>> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        out.push(lower_expr(&arg.value, scope)?);
    }
    Ok(out)
}

fn restore_var(scope: &mut ExprScope<'_>, var: &str, prev: Option<VarBinding>) {
    match prev {
        Some(old) => {
            scope.vars.insert(var.to_owned(), old);
        }
        None => {
            scope.vars.remove(var);
        }
    }
}

fn lower_json_operand(expr: &Expression, scope: &mut ExprScope<'_>) -> Result<Box<ast::Expr>> {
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

fn safe_json_array_expr(expr: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(is_json_array_expr(expr.clone()), expr)],
        else_expr: Some(lit_text("[]")),
    })
}

/// Checks whether `expr` is a valid JSON text (flag 1) or JSONB blob (flag 8)
/// representing a JSON array. Uses a guarded `CASE` so `json_type()` is never
/// evaluated on non-JSON strings (which would raise `malformed JSON`).
fn is_json_array_expr(expr: Box<ast::Expr>) -> Box<ast::Expr> {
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

fn expr_uses_var_in_numeric_op(expr: &Expression, var: &str) -> bool {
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

fn validate_boolean_operand(expr: &Expression) -> Result<()> {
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

fn is_definitely_numeric(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Literal(Literal::Integer(_) | Literal::Real(_))
    )
}

fn is_container_expr(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::List(_)
            | Expression::Map(_)
            | Expression::ListComprehension { .. }
            | Expression::Slice { .. }
    )
}
