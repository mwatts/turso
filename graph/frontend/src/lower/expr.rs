//! Direct Cypher `Expression` -> `turso_ast::Expr` compiler.

use std::collections::HashMap;

use turso_ast as ast;
use turso_graph_cypher::{
    BinaryOperator, Expression, Literal, QuantifierKind, Spanned, UnaryOperator,
};

use crate::error::{Error, Result};
use crate::functions::{
    FUNC_CYPHER_ADD, FUNC_CYPHER_CONCAT, FUNC_CYPHER_DIV, FUNC_CYPHER_EQUALS, FUNC_CYPHER_SUB,
    FUNC_DATETIME_ADD_DURATION, FUNC_DATETIME_SUB_DURATION, FUNC_DURATION_BETWEEN,
    FUNC_DURATION_MAKE, FUNC_DURATION_PARSE, FUNC_SPLIT, FUNC_TEMPORAL_MAKE, FUNC_TEMPORAL_NOW,
    FUNC_TEMPORAL_PARSE, FUNC_TEMPORAL_TRUNCATE,
};
use crate::lower::ast_builder::{
    and_all, bin, exists, fn_call, fn_call_star, fn_call_with_distinct, id, is_not_null, is_null,
    json_path_literal, lit_bool, lit_int, lit_null, lit_real, lit_text, one_select, or_all,
    param_named, qual, result_col, select_from_one, subquery, table_call, table_ref, unary,
};
use crate::lower::LowerOptions;
use crate::schema_init::owned_labels_table;

/// How a bound Cypher variable is represented in the active SQL `FROM` scope.
#[derive(Debug, Clone)]
pub(crate) enum VarBinding {
    /// Owned node row in `__turso_internal_g_n{id}` aliased as `alias`.
    OwnedNode { alias: String, graph_id: i64 },
    /// Owned edge row in `__turso_internal_g_e{id}` aliased as `alias`.
    OwnedEdge { alias: String },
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
        source_name: String,
    },
    /// Scalar / projected column (from `WITH`, `UNWIND`, or `CALL`).
    Scalar { expr: Box<ast::Expr> },
}

/// Active variable bindings and parameter numbering during lowering.
pub(crate) struct ExprScope {
    pub(crate) options: LowerOptions,
    pub(crate) vars: HashMap<String, VarBinding>,
    pub(crate) params: HashMap<String, u32>,
}

impl ExprScope {
    pub(crate) fn new(options: LowerOptions) -> Self {
        Self {
            options,
            vars: HashMap::new(),
            params: HashMap::new(),
        }
    }

    pub(crate) fn param_index(&mut self, name: &str) -> u32 {
        let next = self.params.len() as u32 + 1;
        *self.params.entry(name.to_owned()).or_insert(next)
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
pub(crate) fn lower_expr(expr: &Expression, scope: &mut ExprScope) -> Result<Box<ast::Expr>> {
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
            let inner = lower_expr(&operand.value, scope)?;
            Ok(match operator {
                UnaryOperator::Not => unary(ast::UnaryOperator::Not, inner),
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
        Expression::Index { base, index } => {
            let base_expr = lower_expr(&base.value, scope)?;
            let idx_expr = lower_expr(&index.value, scope)?;
            let path = bin(
                bin(lit_text("$["), ast::Operator::Concat, idx_expr),
                ast::Operator::Concat,
                lit_text("]"),
            );
            Ok(fn_call("json_extract", vec![base_expr, path]))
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
        other => Err(Error::not_supported(format!(
            "expression form not yet lowered in turso_ast compiler: {other:?}"
        ))),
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

fn lower_variable(var: &str, scope: &ExprScope) -> Result<Box<ast::Expr>> {
    match scope.vars.get(var) {
        Some(VarBinding::OwnedNode { alias, .. }) => Ok(qual(alias, "id")),
        Some(VarBinding::OwnedEdge { alias }) => Ok(qual(alias, "id")),
        Some(VarBinding::AdoptedNode { alias, id_col, .. })
        | Some(VarBinding::AdoptedEdge { alias, id_col, .. }) => Ok(qual(alias, id_col)),
        Some(VarBinding::Scalar { expr }) => Ok(expr.clone()),
        None => Ok(id(var)),
    }
}

fn lower_property(
    entity: &Expression,
    prop: &str,
    scope: &mut ExprScope,
) -> Result<Box<ast::Expr>> {
    if let Expression::Variable(var) = entity {
        match scope.vars.get(var) {
            Some(VarBinding::OwnedNode { alias, .. }) | Some(VarBinding::OwnedEdge { alias }) => {
                // Uses core/json in-place SIMD JSONB path lookup directly.
                return Ok(fn_call(
                    "jsonb_extract",
                    vec![qual(alias, "props"), json_path_literal(prop)],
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
    Ok(fn_call("json_extract", vec![base, json_path_literal(prop)]))
}

fn lower_binary(
    left: &Expression,
    op: BinaryOperator,
    right: &Expression,
    scope: &mut ExprScope,
) -> Result<Box<ast::Expr>> {
    match op {
        BinaryOperator::Or => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::Or,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::And => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::And,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::Xor => {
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
            if matches!(left, Expression::List(_) | Expression::Map(_))
                || matches!(right, Expression::List(_) | Expression::Map(_))
            {
                Ok(scope.cypher_call(FUNC_CYPHER_EQUALS, "cypher_equals", vec![l, r]))
            } else {
                Ok(bin(l, ast::Operator::Equals, r))
            }
        }
        BinaryOperator::NotEqual => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(bin(l, ast::Operator::NotEquals, r))
        }
        BinaryOperator::Less => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::Less,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::LessOrEqual => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::LessEquals,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::Greater => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::Greater,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::GreaterOrEqual => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::GreaterEquals,
            lower_expr(right, scope)?,
        )),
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
            let sub = select_from_one(
                None,
                one_select(
                    false,
                    vec![result_col(lit_int(1), None)],
                    Some(ast::FromClause {
                        select: table_call("json_each", vec![r], Some("_in")),
                        joins: Vec::new(),
                    }),
                    Some(bin(qual("_in", "value"), ast::Operator::Equals, l)),
                    None,
                ),
                Vec::new(),
                None,
            );
            Ok(exists(sub))
        }
        BinaryOperator::JsonGet => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::ArrowRight,
            lower_expr(right, scope)?,
        )),
        BinaryOperator::JsonGetText => Ok(bin(
            lower_expr(left, scope)?,
            ast::Operator::ArrowRightShift,
            lower_expr(right, scope)?,
        )),
        other => Err(Error::not_supported(format!(
            "binary operator `{other:?}` not yet supported in direct AST compiler"
        ))),
    }
}

fn lower_has_labels(
    operand: &Expression,
    labels: &[Spanned<String>],
    scope: &mut ExprScope,
) -> Result<Box<ast::Expr>> {
    if labels.is_empty() {
        return Ok(lit_bool(true));
    }
    if let Expression::Variable(var) = operand {
        match scope.vars.get(var) {
            Some(VarBinding::OwnedNode { alias, graph_id }) => {
                let lbl_table = owned_labels_table(*graph_id);
                let mut checks = Vec::with_capacity(labels.len());
                for lbl in labels {
                    let sub = select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(lit_int(1), None)],
                            Some(ast::FromClause {
                                select: table_ref(&lbl_table, Some("_hl")),
                                joins: Vec::new(),
                            }),
                            Some(bin(
                                bin(
                                    qual("_hl", "label"),
                                    ast::Operator::Equals,
                                    lit_text(&lbl.value),
                                ),
                                ast::Operator::And,
                                bin(qual("_hl", "nid"), ast::Operator::Equals, qual(alias, "id")),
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
                    .all(|l| l.value.eq_ignore_ascii_case(source_name));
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
    scope: &mut ExprScope,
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
                    Some(VarBinding::OwnedNode { alias, .. }) => {
                        return Ok(fn_call("json", vec![qual(alias, "labels")]));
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
                    Some(VarBinding::OwnedEdge { alias }) => {
                        return Ok(qual(alias, "type"));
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
        "properties" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("properties() requires 1 argument"))?;
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedNode { alias, .. })
                    | Some(VarBinding::OwnedEdge { alias }) => {
                        return Ok(fn_call("json", vec![qual(alias, "props")]));
                    }
                    _ => {}
                }
            }
            lower_expr(&arg.value, scope)
        }
        "collect" => {
            let lowered = lower_args(arguments, scope)?;
            Ok(fn_call_with_distinct("json_group_array", lowered, distinct))
        }
        "tolower" | "lower" => Ok(fn_call("lower", lower_args(arguments, scope)?)),
        "toupper" | "upper" => Ok(fn_call("upper", lower_args(arguments, scope)?)),
        "ltrim" => Ok(fn_call("ltrim", lower_args(arguments, scope)?)),
        "rtrim" => Ok(fn_call("rtrim", lower_args(arguments, scope)?)),
        "trim" => Ok(fn_call("trim", lower_args(arguments, scope)?)),
        "substring" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() >= 2 {
                // Cypher substring is 0-based; SQLite substr is 1-based.
                args[1] = bin(args[1].clone(), ast::Operator::Add, lit_int(1));
            }
            Ok(fn_call("substr", args))
        }
        "size" => {
            let args = lower_args(arguments, scope)?;
            let arg = args
                .into_iter()
                .next()
                .ok_or_else(|| Error::catalog("size() requires 1 argument"))?;
            Ok(Box::new(ast::Expr::Case {
                base: None,
                when_then_pairs: vec![(
                    bin(
                        fn_call("json_valid", vec![arg.clone()]),
                        ast::Operator::And,
                        bin(
                            fn_call("json_type", vec![arg.clone()]),
                            ast::Operator::Equals,
                            lit_text("array"),
                        ),
                    ),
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
        "date.truncate"
        | "time.truncate"
        | "localtime.truncate"
        | "datetime.truncate"
        | "localdatetime.truncate" => {
            let args = lower_args(arguments, scope)?;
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
        "datetime_add_duration" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_DATETIME_ADD_DURATION, "datetime_add_duration", args))
        }
        "datetime_sub_duration" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_DATETIME_SUB_DURATION, "datetime_sub_duration", args))
        }
        "tointeger" => Ok(Box::new(ast::Expr::Cast {
            expr: lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null),
            type_name: Some(ast::Type {
                name: "INTEGER".to_owned(),
                size: None,
                array_dimensions: 0,
            }),
        })),
        "tofloat" => Ok(Box::new(ast::Expr::Cast {
            expr: lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null),
            type_name: Some(ast::Type {
                name: "REAL".to_owned(),
                size: None,
                array_dimensions: 0,
            }),
        })),
        "tostring" => Ok(Box::new(ast::Expr::Cast {
            expr: lower_args(arguments, scope)?
                .into_iter()
                .next()
                .unwrap_or_else(lit_null),
            type_name: Some(ast::Type {
                name: "TEXT".to_owned(),
                size: None,
                array_dimensions: 0,
            }),
        })),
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
    scope: &mut ExprScope,
) -> Result<Box<ast::Expr>> {
    let list_expr = lower_expr(list, scope)?;
    let prev = scope.vars.insert(
        var.to_owned(),
        VarBinding::Scalar {
            expr: qual("_q", "value"),
        },
    );
    let pred_expr = lower_expr(predicate, scope)?;
    match prev {
        Some(old) => {
            scope.vars.insert(var.to_owned(), old);
        }
        None => {
            scope.vars.remove(var);
        }
    }
    let from = Some(ast::FromClause {
        select: table_call("json_each", vec![list_expr], Some("_q")),
        joins: Vec::new(),
    });
    match kind {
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
            Ok(exists(sel))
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
            Ok(unary(ast::UnaryOperator::Not, exists(sel)))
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
            Ok(unary(ast::UnaryOperator::Not, exists(sel)))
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
            Ok(bin(subquery(sel), ast::Operator::Equals, lit_int(1)))
        }
    }
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast::Expr::FunctionCall takes Vec<Box<Expr>>"
)]
fn lower_args(args: &[Spanned<Expression>], scope: &mut ExprScope) -> Result<Vec<Box<ast::Expr>>> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        out.push(lower_expr(&arg.value, scope)?);
    }
    Ok(out)
}

fn is_definitely_numeric(expr: &Expression) -> bool {
    matches!(
        expr,
        Expression::Literal(Literal::Integer(_) | Literal::Real(_))
    )
}
