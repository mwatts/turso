//! Binary, comparison, string/regex predicate, JSON operator, and label-check lowering.

use turso_ast as ast;
use turso_graph_cypher::{BinaryOperator, Expression, Spanned};

use crate::error::{Error, Result};
use crate::functions::{
    FUNC_CYPHER_ADD, FUNC_CYPHER_COMPARE, FUNC_CYPHER_CONCAT, FUNC_CYPHER_DIV, FUNC_CYPHER_EQUALS,
    FUNC_CYPHER_IN, FUNC_CYPHER_JSON_OP, FUNC_CYPHER_MUL, FUNC_CYPHER_REGEX_MATCH,
    FUNC_CYPHER_STR_PRED, FUNC_CYPHER_SUB,
};
use crate::lower::ast_builder::{
    and_all, bin, exists, fn_call, is_null, lit_bool, lit_int, lit_null, lit_text, one_select,
    qual, result_col, select_from_one, table_ref, unary,
};

use super::{
    is_container_expr, is_definitely_numeric, lower_expr, lower_json_operand,
    validate_boolean_operand, ExprScope, VarBinding,
};

pub(super) fn lower_binary(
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
            if is_container_expr(left)
                || is_container_expr(right)
                || may_yield_nan(left)
                || may_yield_nan(right)
            {
                Ok(scope.cypher_call(FUNC_CYPHER_EQUALS, "cypher_equals", vec![l, r]))
            } else {
                Ok(bin(l, ast::Operator::Equals, r))
            }
        }
        BinaryOperator::NotEqual => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if is_container_expr(left)
                || is_container_expr(right)
                || may_yield_nan(left)
                || may_yield_nan(right)
            {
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
            if is_definitely_numeric(left) && is_definitely_numeric(right) {
                let sql_op = match op {
                    BinaryOperator::Less => ast::Operator::Less,
                    BinaryOperator::LessOrEqual => ast::Operator::LessEquals,
                    BinaryOperator::Greater => ast::Operator::Greater,
                    BinaryOperator::GreaterOrEqual => ast::Operator::GreaterEquals,
                    _ => unreachable!(),
                };
                Ok(bin(l, sql_op, r))
            } else {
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
        BinaryOperator::Multiply => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            if is_definitely_numeric(left) && is_definitely_numeric(right) {
                Ok(bin(l, ast::Operator::Multiply, r))
            } else {
                Ok(scope.cypher_call(FUNC_CYPHER_MUL, "cypher_mul", vec![l, r]))
            }
        }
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
            Ok(scope.cypher_call(
                FUNC_CYPHER_STR_PRED,
                "cypher_str_pred",
                vec![lit_text("starts_with"), l, r],
            ))
        }
        BinaryOperator::EndsWith => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(
                FUNC_CYPHER_STR_PRED,
                "cypher_str_pred",
                vec![lit_text("ends_with"), l, r],
            ))
        }
        BinaryOperator::Contains => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(
                FUNC_CYPHER_STR_PRED,
                "cypher_str_pred",
                vec![lit_text("contains"), l, r],
            ))
        }
        BinaryOperator::RegexMatch => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_REGEX_MATCH, "cypher_regex_match", vec![l, r]))
        }
        BinaryOperator::In => {
            let l = lower_expr(left, scope)?;
            let r = lower_expr(right, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_IN, "cypher_in", vec![l, r]))
        }
        BinaryOperator::VectorL2 => {
            let l = fn_call("vector", vec![lower_expr(left, scope)?]);
            let r = fn_call("vector", vec![lower_expr(right, scope)?]);
            Ok(fn_call("vector_distance_l2", vec![l, r]))
        }
        BinaryOperator::VectorCosine => {
            let l = fn_call("vector", vec![lower_expr(left, scope)?]);
            let r = fn_call("vector", vec![lower_expr(right, scope)?]);
            Ok(fn_call("vector_distance_cos", vec![l, r]))
        }
        BinaryOperator::VectorInnerProduct => {
            let l = fn_call("vector", vec![lower_expr(left, scope)?]);
            let r = fn_call("vector", vec![lower_expr(right, scope)?]);
            Ok(fn_call("vector_distance_dot", vec![l, r]))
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
    }
}

pub(super) fn lower_has_labels(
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
                labels_table,
                ..
            }) => {
                let mut checks = Vec::with_capacity(labels.len());
                for lbl in labels {
                    let hl_alias = scope.fresh_alias("hl");
                    let sub = select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(lit_int(1), None)],
                            Some(ast::FromClause {
                                select: table_ref(&labels_table, Some(&hl_alias)),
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
                let check = and_all(checks).unwrap_or_else(|| lit_bool(true));
                return Ok(Box::new(ast::Expr::Case {
                    base: None,
                    when_then_pairs: vec![(is_null(qual(&alias, &id_col)), lit_null())],
                    else_expr: Some(check),
                }));
            }
            Some(VarBinding::OwnedEdge {
                alias,
                id_col,
                type_col,
                ..
            }) => {
                let checks: Vec<Box<ast::Expr>> = labels
                    .iter()
                    .map(|lbl| {
                        bin(
                            qual(&alias, &type_col),
                            ast::Operator::Equals,
                            lit_text(&lbl.value),
                        )
                    })
                    .collect();
                let check = and_all(checks).unwrap_or_else(|| lit_bool(true));
                return Ok(Box::new(ast::Expr::Case {
                    base: None,
                    when_then_pairs: vec![(is_null(qual(&alias, &id_col)), lit_null())],
                    else_expr: Some(check),
                }));
            }
            Some(VarBinding::AdoptedNode {
                alias,
                id_col,
                source_name,
            })
            | Some(VarBinding::AdoptedEdge {
                alias,
                id_col,
                source_name,
                ..
            }) => {
                let matches_all = labels
                    .iter()
                    .all(|l| l.value.eq_ignore_ascii_case(&source_name));
                return Ok(Box::new(ast::Expr::Case {
                    base: None,
                    when_then_pairs: vec![(is_null(qual(&alias, &id_col)), lit_null())],
                    else_expr: Some(lit_bool(matches_all)),
                }));
            }
            _ => {}
        }
    }
    Err(Error::not_supported(
        "label predicate requires a bound node variable",
    ))
}

fn may_yield_nan(expr: &Expression) -> bool {
    match expr {
        Expression::Binary {
            operator: BinaryOperator::Divide | BinaryOperator::Modulo | BinaryOperator::Power,
            ..
        } => true,
        Expression::Variable(v) => {
            v.eq_ignore_ascii_case("nan")
                || v.eq_ignore_ascii_case("inf")
                || v.eq_ignore_ascii_case("infinity")
        }
        Expression::Unary { operand, .. } => may_yield_nan(&operand.value),
        _ => false,
    }
}
