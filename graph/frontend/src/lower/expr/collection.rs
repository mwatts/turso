//! Index, slice, list comprehension, `reduce(...)`, and list quantifier lowering.

use turso_ast as ast;
use turso_graph_cypher::{Expression, Literal, MapProjectionItem, QuantifierKind, Spanned};

use crate::error::{Error, Result};
use crate::functions::FUNC_CYPHER_INDEX;
use crate::lower::ast_builder::{
    and_all, bin, cte, exists, fn_call, fn_call_star, id, is_null, json_path_literal, lit_int,
    lit_null, lit_text, one_select, or_all, qual, result_col, select_from_one, sorted_col,
    subquery, table_call, table_ref, unary,
};

use super::{
    expr_uses_var_in_numeric_op, is_json_array_expr, lower_expr, lower_json_operand,
    lower_property, lower_variable, restore_var, safe_json_array_expr, ExprScope, VarBinding,
};

pub(super) fn lower_map_projection(
    var_name: &str,
    items: &[MapProjectionItem],
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let binding = scope.vars.get(var_name).cloned().ok_or_else(|| {
        Error::cypher(
            crate::error::STATUS_SYNTAX_ERROR,
            format!("UndefinedVariable: `{var_name}` is not defined"),
        )
    })?;

    let (null_check, base_props_json) = match &binding {
        VarBinding::OwnedNode {
            alias,
            id_col,
            props_col,
            ..
        }
        | VarBinding::OwnedEdge {
            alias,
            id_col,
            props_col,
            ..
        } => (
            qual(alias, id_col),
            fn_call("json", vec![qual(alias, props_col)]),
        ),
        VarBinding::AdoptedNode { alias, id_col, .. }
        | VarBinding::AdoptedEdge { alias, id_col, .. } => (qual(alias, id_col), lit_text("{}")),
        VarBinding::Path { nodes_expr, .. } => (nodes_expr.clone(), lit_text("{}")),
        VarBinding::Scalar { expr } => {
            let checked = scope.cypher_call(
                crate::functions::FUNC_CYPHER_PROP_GET,
                "cypher_prop_get",
                vec![expr.clone(), lit_text("__turso_require_map__")],
            );
            (checked.clone(), fn_call("json", vec![checked]))
        }
    };

    let has_all = items
        .iter()
        .any(|i| matches!(i, MapProjectionItem::AllProperties(_)));
    let mut acc = if has_all {
        fn_call("coalesce", vec![base_props_json, lit_text("{}")])
    } else {
        fn_call("json", vec![lit_text("{}")])
    };

    let var_expr = Expression::Variable(var_name.to_owned());
    for item in items {
        let (key, val_expr, is_literal_text) = match item {
            MapProjectionItem::AllProperties(_) => continue,
            MapProjectionItem::Property(prop) => {
                let val = lower_property(&var_expr, &prop.value, scope)?;
                (prop.value.as_str(), val, false)
            }
            MapProjectionItem::Literal { key, value } => {
                let val = lower_expr(&value.value, scope)?;
                let is_lit_text = matches!(value.value, Expression::Literal(Literal::Text(_)));
                (key.value.as_str(), val, is_lit_text)
            }
            MapProjectionItem::Variable(var) => {
                let val = lower_variable(&var.value, scope)?;
                (var.value.as_str(), val, false)
            }
        };
        let embedded = if is_literal_text {
            val_expr
        } else {
            embed_json_if_container(val_expr)
        };
        acc = fn_call("json_set", vec![acc, json_path_literal(key), embedded]);
    }

    Ok(fn_call(
        "json",
        vec![Box::new(ast::Expr::Case {
            base: None,
            when_then_pairs: vec![(is_null(null_check), lit_null())],
            else_expr: Some(acc),
        })],
    ))
}

fn embed_json_if_container(expr: Box<ast::Expr>) -> Box<ast::Expr> {
    let is_text = bin(
        fn_call("typeof", vec![expr.clone()]),
        ast::Operator::Equals,
        lit_text("text"),
    );
    let first_ch = fn_call("substr", vec![expr.clone(), lit_int(1), lit_int(1)]);
    let starts_container = or_all(vec![
        bin(first_ch.clone(), ast::Operator::Equals, lit_text("[")),
        bin(first_ch, ast::Operator::Equals, lit_text("{")),
    ])
    .expect("two items");
    let valid = fn_call("json_valid", vec![expr.clone()]);
    let cond = and_all(vec![is_text, starts_container, valid]).expect("non-empty");
    Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs: vec![(cond, fn_call("json", vec![expr.clone()]))],
        else_expr: Some(expr),
    })
}

pub(super) fn lower_index(
    base: &Expression,
    index: &Expression,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let base_expr = lower_json_operand(base, scope)?;
    let idx_expr = lower_expr(index, scope)?;
    Ok(scope.cypher_call(FUNC_CYPHER_INDEX, "cypher_index", vec![base_expr, idx_expr]))
}

pub(super) fn lower_slice(
    base: &Expression,
    from: Option<&Spanned<Expression>>,
    to: Option<&Spanned<Expression>>,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let base_expr = lower_expr(base, scope)?;
    let alias = scope.fresh_alias("sl");
    let len_expr = fn_call("json_array_length", vec![base_expr.clone()]);

    let mut preds = Vec::new();
    let mut null_bound_checks = Vec::new();
    if let Some(f) = from {
        let f_expr = lower_expr(&f.value, scope)?;
        null_bound_checks.push(is_null(f_expr.clone()));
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
        null_bound_checks.push(is_null(t_expr.clone()));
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
    let mut when_then_pairs = Vec::new();
    if let Some(any_null) = or_all(null_bound_checks) {
        when_then_pairs.push((any_null, lit_null()));
    }
    when_then_pairs.push((is_json_array_expr(base_expr), subquery(sel)));
    Ok(Box::new(ast::Expr::Case {
        base: None,
        when_then_pairs,
        else_expr: Some(lit_null()),
    }))
}

pub(super) fn lower_list_comprehension(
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

pub(super) fn lower_reduce(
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

pub(super) fn lower_quantifier(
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
