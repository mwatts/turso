//! Ergonomic `turso_ast` constructors emitting clean, unwrapped AST nodes.

use std::num::NonZeroU32;

use turso_ast as ast;

pub(crate) fn name(text: impl Into<String>) -> ast::Name {
    ast::Name::exact(text.into())
}

pub(crate) fn qname(table: impl Into<String>) -> ast::QualifiedName {
    ast::QualifiedName::single(name(table))
}

pub(crate) fn id(col: impl Into<String>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Id(name(col)))
}

pub(crate) fn qual(alias: impl Into<String>, col: impl Into<String>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Qualified(name(alias), name(col)))
}

pub(crate) fn lit_null() -> Box<ast::Expr> {
    Box::new(ast::Expr::Literal(ast::Literal::Null))
}

pub(crate) fn lit_int(value: i64) -> Box<ast::Expr> {
    if value < 0 {
        // Wrap negative integer as unary minus over positive numeric literal
        // so `i64::MIN` and standard SQLite AST conventions match parser output.
        let mag = value.unsigned_abs().to_string();
        unary(
            ast::UnaryOperator::Negative,
            Box::new(ast::Expr::Literal(ast::Literal::Numeric(mag))),
        )
    } else {
        Box::new(ast::Expr::Literal(ast::Literal::Numeric(value.to_string())))
    }
}

pub(crate) fn lit_real(value: f64) -> Box<ast::Expr> {
    if value.is_nan() {
        return Box::new(ast::Expr::Literal(ast::Literal::Null));
    }
    let formatted = if value.fract() == 0.0 && value.is_finite() {
        format!("{value:.1}")
    } else {
        value.to_string()
    };
    if let Some(rest) = formatted.strip_prefix('-') {
        unary(
            ast::UnaryOperator::Negative,
            Box::new(ast::Expr::Literal(ast::Literal::Numeric(rest.to_owned()))),
        )
    } else {
        Box::new(ast::Expr::Literal(ast::Literal::Numeric(formatted)))
    }
}

pub(crate) fn lit_bool(value: bool) -> Box<ast::Expr> {
    lit_int(i64::from(value))
}

pub(crate) fn lit_text(value: &str) -> Box<ast::Expr> {
    let escaped = value.replace('\'', "''");
    Box::new(ast::Expr::Literal(ast::Literal::String(format!(
        "'{escaped}'"
    ))))
}

pub(crate) fn param_named(index: u32, raw_name: &str) -> Box<ast::Expr> {
    let marker = if raw_name.starts_with('$') {
        raw_name.to_owned()
    } else {
        format!("${raw_name}")
    };
    Box::new(ast::Expr::Parameter(ast::Parameter {
        index: NonZeroU32::new(index.max(1)).expect("index >= 1"),
        kind: ast::ParameterKind::Named(marker.into_boxed_str()),
    }))
}

pub(crate) fn bin(lhs: Box<ast::Expr>, op: ast::Operator, rhs: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Binary(lhs, op, rhs))
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast stores expressions as Box<ast::Expr>"
)]
pub(crate) fn and_all(mut exprs: Vec<Box<ast::Expr>>) -> Option<Box<ast::Expr>> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, next| bin(acc, ast::Operator::And, next)))
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast stores expressions as Box<ast::Expr>"
)]
pub(crate) fn or_all(mut exprs: Vec<Box<ast::Expr>>) -> Option<Box<ast::Expr>> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, next| bin(acc, ast::Operator::Or, next)))
}

pub(crate) fn unary(op: ast::UnaryOperator, expr: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::Unary(op, expr))
}

pub(crate) fn is_null(expr: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::IsNull(expr))
}

pub(crate) fn is_not_null(expr: Box<ast::Expr>) -> Box<ast::Expr> {
    Box::new(ast::Expr::NotNull(expr))
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast::Expr::FunctionCall takes Vec<Box<Expr>>"
)]
pub(crate) fn fn_call(func_name: &str, args: Vec<Box<ast::Expr>>) -> Box<ast::Expr> {
    fn_call_with_distinct(func_name, args, false)
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast::Expr::FunctionCall takes Vec<Box<Expr>>"
)]
pub(crate) fn fn_call_with_distinct(
    func_name: &str,
    args: Vec<Box<ast::Expr>>,
    distinct: bool,
) -> Box<ast::Expr> {
    Box::new(ast::Expr::FunctionCall {
        name: name(func_name),
        distinctness: distinct.then_some(ast::Distinctness::Distinct),
        args,
        order_by: Vec::new(),
        within_group: Vec::new(),
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: None,
        },
        schema_expr: ast::SchemaExprCall(None),
    })
}

pub(crate) fn fn_call_star(func_name: &str) -> Box<ast::Expr> {
    Box::new(ast::Expr::FunctionCallStar {
        name: name(func_name),
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: None,
        },
        schema_expr: ast::SchemaExprCall(None),
    })
}

pub(crate) fn exists(select: ast::Select) -> Box<ast::Expr> {
    Box::new(ast::Expr::Exists(Box::new(select)))
}

pub(crate) fn subquery(select: ast::Select) -> Box<ast::Expr> {
    Box::new(ast::Expr::Subquery(Box::new(select)))
}

pub(crate) fn result_col(expr: Box<ast::Expr>, alias: Option<&str>) -> ast::ResultColumn {
    ast::ResultColumn::Expr(expr, alias.map(|a| ast::As::As(name(a))))
}

pub(crate) fn table_ref(table: &str, alias: Option<&str>) -> Box<ast::SelectTable> {
    Box::new(ast::SelectTable::Table(
        qname(table),
        alias.map(|a| ast::As::As(name(a))),
        None,
    ))
}

#[expect(
    clippy::vec_box,
    reason = "turso_ast::SelectTable::TableCall takes Vec<Box<Expr>>"
)]
pub(crate) fn table_call(
    func_name: &str,
    args: Vec<Box<ast::Expr>>,
    alias: Option<&str>,
) -> Box<ast::SelectTable> {
    Box::new(ast::SelectTable::TableCall(
        qname(func_name),
        args,
        alias.map(|a| ast::As::As(name(a))),
    ))
}

pub(crate) fn lateral_subquery(select: ast::Select, alias: &str) -> Box<ast::SelectTable> {
    Box::new(ast::SelectTable::Select {
        select,
        alias: Some(ast::As::As(name(alias))),
        lateral: true,
    })
}

pub(crate) fn join_inner(
    table: Box<ast::SelectTable>,
    on: Option<Box<ast::Expr>>,
) -> ast::JoinedSelectTable {
    ast::JoinedSelectTable {
        operator: ast::JoinOperator::TypedJoin(Some(ast::JoinType::INNER)),
        table,
        constraint: on.map(ast::JoinConstraint::On),
    }
}

pub(crate) fn join_left(
    table: Box<ast::SelectTable>,
    on: Box<ast::Expr>,
) -> ast::JoinedSelectTable {
    ast::JoinedSelectTable {
        operator: ast::JoinOperator::TypedJoin(Some(ast::JoinType::LEFT)),
        table,
        constraint: Some(ast::JoinConstraint::On(on)),
    }
}

pub(crate) fn join_cross(table: Box<ast::SelectTable>) -> ast::JoinedSelectTable {
    ast::JoinedSelectTable {
        operator: ast::JoinOperator::TypedJoin(Some(ast::JoinType::CROSS)),
        table,
        constraint: None,
    }
}

pub(crate) fn one_select(
    distinct: bool,
    columns: Vec<ast::ResultColumn>,
    from: Option<ast::FromClause>,
    where_clause: Option<Box<ast::Expr>>,
    group_by: Option<ast::GroupBy>,
) -> ast::OneSelect {
    ast::OneSelect::Select {
        distinctness: distinct.then_some(ast::SelectDistinctness::Distinct),
        columns,
        from,
        where_clause,
        group_by,
        window_clause: Vec::new(),
    }
}

pub(crate) fn select_from_one(
    with: Option<ast::With>,
    select: ast::OneSelect,
    order_by: Vec<ast::SortedColumn>,
    limit: Option<ast::Limit>,
) -> ast::Select {
    ast::Select {
        with,
        body: ast::SelectBody {
            select,
            compounds: Vec::new(),
        },
        order_by,
        limit,
    }
}

pub(crate) fn cte(tbl_name: &str, col_names: &[&str], select: ast::Select) -> ast::CommonTableExpr {
    ast::CommonTableExpr {
        tbl_name: name(tbl_name),
        columns: col_names
            .iter()
            .map(|c| ast::IndexedColumn {
                col_name: name(*c),
                collation_name: None,
                order: None,
            })
            .collect(),
        materialized: ast::Materialized::Any,
        select,
    }
}

pub(crate) fn sorted_col(expr: Box<ast::Expr>, descending: bool) -> ast::SortedColumn {
    ast::SortedColumn {
        expr,
        order: Some(if descending {
            ast::SortOrder::Desc
        } else {
            ast::SortOrder::Asc
        }),
        nulls: None,
    }
}

pub(crate) fn json_path_literal(prop: &str) -> Box<ast::Expr> {
    let escaped = prop.replace('"', "\\\"");
    let path = if prop.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        format!("$.{prop}")
    } else {
        format!("$.\"{escaped}\"")
    };
    lit_text(&path)
}
