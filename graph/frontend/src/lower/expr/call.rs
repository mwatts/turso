//! Scalar, aggregate, math, string, list, graph, and temporal function lowering.

use turso_ast as ast;
use turso_graph_cypher::{Expression, Spanned};

use crate::error::{Error, Result};
use crate::functions::{
    FUNC_CYPHER_CAST, FUNC_CYPHER_CAST_LIST, FUNC_CYPHER_COT, FUNC_CYPHER_IS_EMPTY,
    FUNC_CYPHER_MIN_MAX, FUNC_CYPHER_PERCENTILE_CONT, FUNC_CYPHER_PERCENTILE_DISC,
    FUNC_CYPHER_RAISE, FUNC_CYPHER_RANGE, FUNC_CYPHER_REVERSE, FUNC_CYPHER_STDEV,
    FUNC_CYPHER_VECTOR_OP, FUNC_DATETIME_ADD_DURATION, FUNC_DATETIME_SUB_DURATION,
    FUNC_DURATION_BETWEEN, FUNC_DURATION_MAKE, FUNC_DURATION_PARSE, FUNC_SPLIT, FUNC_TEMPORAL_GET,
    FUNC_TEMPORAL_MAKE, FUNC_TEMPORAL_NOW, FUNC_TEMPORAL_PARSE, FUNC_TEMPORAL_TRUNCATE,
};
use crate::lower::ast_builder::{
    bin, fn_call, fn_call_star, fn_call_with_distinct, is_not_null, is_null, lit_int, lit_null,
    lit_real, lit_text, one_select, qual, result_col, select_from_one, subquery, table_call,
    table_ref,
};

use super::{
    contains_aggregate, is_definitely_numeric, is_json_array_expr, lower_args, lower_expr,
    ExprScope, VarBinding,
};

pub(crate) fn lower_function(
    fn_name: &str,
    arguments: &[Spanned<Expression>],
    distinct: bool,
    star: bool,
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let lc = fn_name.to_ascii_lowercase();
    if !matches!(
        lc.as_str(),
        "exists" | "shortestpath" | "allshortestpaths" | "size"
    ) && arguments
        .iter()
        .any(|a| matches!(a.value, Expression::PatternPredicate { .. }))
    {
        return Err(Error::cypher(
            crate::error::STATUS_SYNTAX_ERROR,
            "UnexpectedSyntax: pattern expression cannot be used as a function argument",
        ));
    }
    if matches!(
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
    ) && arguments.iter().any(|a| contains_aggregate(&a.value))
    {
        return Err(Error::cypher(
            crate::error::STATUS_SYNTAX_ERROR,
            "NestedAggregation: aggregate functions cannot be nested",
        ));
    }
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
        "elementid" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("elementId() requires 1 argument"))?;
            let id_expr = lower_expr(&arg.value, scope)?;
            Ok(Box::new(ast::Expr::Cast {
                expr: id_expr,
                type_name: Some(ast::Type {
                    name: "TEXT".to_owned(),
                    size: None,
                    array_dimensions: 0,
                }),
            }))
        }
        "labels" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog("labels() requires 1 argument"))?;
            if matches!(
                arg.value,
                Expression::Literal(turso_graph_cypher::Literal::Null)
            ) {
                return Ok(lit_null());
            }
            if matches!(
                arg.value,
                Expression::Literal(_) | Expression::List(_) | Expression::Map(_)
            ) {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "InvalidArgumentType: labels() requires a node",
                ));
            }
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedNode {
                        alias, labels_col, ..
                    }) => {
                        return Ok(fn_call("json", vec![qual(alias, labels_col)]));
                    }
                    Some(VarBinding::AdoptedNode {
                        alias,
                        id_col,
                        source_name,
                    }) => {
                        return Ok(Box::new(ast::Expr::Case {
                            base: None,
                            when_then_pairs: vec![(is_null(qual(alias, id_col)), lit_null())],
                            else_expr: Some(fn_call("json_array", vec![lit_text(source_name)])),
                        }));
                    }
                    Some(
                        VarBinding::OwnedEdge { .. }
                        | VarBinding::AdoptedEdge { .. }
                        | VarBinding::Path { .. },
                    ) => {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            "InvalidArgumentType: labels() requires a node",
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(graph) = scope.graph {
                if graph.owned {
                    let nodes_tbl = graph.owned_nodes_table();
                    let target = lower_expr(&arg.value, scope)?;
                    let alias = scope.fresh_alias("ln");
                    let sel = select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(
                                fn_call("json", vec![qual(&alias, "labels")]),
                                None,
                            )],
                            Some(ast::FromClause {
                                select: table_ref(&nodes_tbl, Some(&alias)),
                                joins: Vec::new(),
                            }),
                            Some(bin(
                                bin(qual(&alias, "id"), ast::Operator::Equals, target.clone()),
                                ast::Operator::And,
                                bin(
                                    fn_call("typeof", vec![target.clone()]),
                                    ast::Operator::Equals,
                                    lit_text("integer"),
                                ),
                            )),
                            None,
                        ),
                        Vec::new(),
                        None,
                    );
                    let raise_expr = scope.cypher_call(
                        FUNC_CYPHER_RAISE,
                        "cypher_raise",
                        vec![lit_text("InvalidArgumentValue: labels() requires a node")],
                    );
                    return Ok(Box::new(ast::Expr::Case {
                        base: None,
                        when_then_pairs: vec![(is_null(target), lit_null())],
                        else_expr: Some(fn_call("coalesce", vec![subquery(sel), raise_expr])),
                    }));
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
            if matches!(
                arg.value,
                Expression::Literal(turso_graph_cypher::Literal::Null)
            ) {
                return Ok(lit_null());
            }
            if matches!(
                arg.value,
                Expression::Literal(_) | Expression::List(_) | Expression::Map(_)
            ) {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "InvalidArgumentType: type() requires a relationship",
                ));
            }
            if let Expression::Variable(var) = &arg.value {
                match scope.vars.get(var) {
                    Some(VarBinding::OwnedEdge {
                        alias, type_col, ..
                    }) => {
                        return Ok(qual(alias, type_col));
                    }
                    Some(VarBinding::AdoptedEdge {
                        alias,
                        id_col,
                        source_name,
                        ..
                    }) => {
                        return Ok(Box::new(ast::Expr::Case {
                            base: None,
                            when_then_pairs: vec![(is_null(qual(alias, id_col)), lit_null())],
                            else_expr: Some(lit_text(source_name)),
                        }));
                    }
                    Some(
                        VarBinding::OwnedNode { .. }
                        | VarBinding::AdoptedNode { .. }
                        | VarBinding::Path { .. },
                    ) => {
                        return Err(Error::cypher(
                            crate::error::STATUS_SYNTAX_ERROR,
                            "InvalidArgumentType: type() requires a relationship",
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(graph) = scope.graph {
                if graph.owned {
                    let edges_tbl = graph.owned_edges_table();
                    let target = lower_expr(&arg.value, scope)?;
                    let alias = scope.fresh_alias("le");
                    let sel = select_from_one(
                        None,
                        one_select(
                            false,
                            vec![result_col(qual(&alias, "type"), None)],
                            Some(ast::FromClause {
                                select: table_ref(&edges_tbl, Some(&alias)),
                                joins: Vec::new(),
                            }),
                            Some(bin(
                                bin(qual(&alias, "id"), ast::Operator::Equals, target.clone()),
                                ast::Operator::And,
                                bin(
                                    fn_call("typeof", vec![target.clone()]),
                                    ast::Operator::Equals,
                                    lit_text("integer"),
                                ),
                            )),
                            None,
                        ),
                        Vec::new(),
                        None,
                    );
                    let raise_expr = scope.cypher_call(
                        FUNC_CYPHER_RAISE,
                        "cypher_raise",
                        vec![lit_text(
                            "InvalidArgumentValue: type() requires a relationship",
                        )],
                    );
                    return Ok(Box::new(ast::Expr::Case {
                        base: None,
                        when_then_pairs: vec![(is_null(target), lit_null())],
                        else_expr: Some(fn_call("coalesce", vec![subquery(sel), raise_expr])),
                    }));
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
        "coalesce" => {
            let args = lower_args(arguments, scope)?;
            if args.is_empty() {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "coalesce() requires at least 1 argument",
                ));
            }
            if args.len() == 1 {
                Ok(args.into_iter().next().expect("len == 1"))
            } else {
                Ok(fn_call("coalesce", args))
            }
        }
        "log" => Ok(fn_call("ln", lower_args(arguments, scope)?)),
        "cot" => {
            let args = lower_args(arguments, scope)?;
            Ok(scope.cypher_call(FUNC_CYPHER_COT, "cypher_cot", args))
        }
        "now" => Ok(scope.cypher_call(
            FUNC_TEMPORAL_NOW,
            "temporal_now",
            vec![lit_text("datetime")],
        )),
        "year" | "month" | "day" => {
            let args = lower_args(arguments, scope)?;
            let val = args
                .into_iter()
                .next()
                .ok_or_else(|| Error::catalog(format!("{lc}() requires 1 argument")))?;
            Ok(scope.cypher_call(FUNC_TEMPORAL_GET, "temporal_get", vec![val, lit_text(&lc)]))
        }
        "percentilecont" | "percentiledisc" => {
            if arguments.len() != 2 {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    format!("{fn_name}() requires 2 arguments"),
                ));
            }
            let val = lower_expr(&arguments[0].value, scope)?;
            let pct = lower_expr(&arguments[1].value, scope)?;
            let agg = Box::new(ast::Expr::FunctionCall {
                name: crate::lower::ast_builder::name("json_group_array"),
                distinctness: distinct.then_some(ast::Distinctness::Distinct),
                args: vec![val.clone()],
                order_by: Vec::new(),
                within_group: Vec::new(),
                filter_over: ast::FunctionTail {
                    filter_clause: Some(is_not_null(val)),
                    over_clause: None,
                },
                schema_expr: ast::SchemaExprCall(None),
            });
            if lc == "percentilecont" {
                Ok(scope.cypher_call(
                    FUNC_CYPHER_PERCENTILE_CONT,
                    "cypher_percentile_cont",
                    vec![agg, pct],
                ))
            } else {
                Ok(scope.cypher_call(
                    FUNC_CYPHER_PERCENTILE_DISC,
                    "cypher_percentile_disc",
                    vec![agg, pct],
                ))
            }
        }
        "stdev" | "stdevp" => {
            let arg = arguments
                .first()
                .ok_or_else(|| Error::catalog(format!("{fn_name}() requires 1 argument")))?;
            let val = lower_expr(&arg.value, scope)?;
            let agg = Box::new(ast::Expr::FunctionCall {
                name: crate::lower::ast_builder::name("json_group_array"),
                distinctness: distinct.then_some(ast::Distinctness::Distinct),
                args: vec![val.clone()],
                order_by: Vec::new(),
                within_group: Vec::new(),
                filter_over: ast::FunctionTail {
                    filter_clause: Some(is_not_null(val)),
                    over_clause: None,
                },
                schema_expr: ast::SchemaExprCall(None),
            });
            let is_sample = i64::from(lc == "stdev");
            Ok(scope.cypher_call(
                FUNC_CYPHER_STDEV,
                "cypher_stdev",
                vec![agg, lit_int(is_sample)],
            ))
        }
        "min" | "max" if arguments.len() == 1 && !is_definitely_numeric(&arguments[0].value) => {
            let val = lower_expr(&arguments[0].value, scope)?;
            let agg = Box::new(ast::Expr::FunctionCall {
                name: crate::lower::ast_builder::name("json_group_array"),
                distinctness: distinct.then_some(ast::Distinctness::Distinct),
                args: vec![val.clone()],
                order_by: Vec::new(),
                within_group: Vec::new(),
                filter_over: ast::FunctionTail {
                    filter_clause: Some(is_not_null(val)),
                    over_clause: None,
                },
                schema_expr: ast::SchemaExprCall(None),
            });
            let is_max = i64::from(lc == "max");
            Ok(scope.cypher_call(
                FUNC_CYPHER_MIN_MAX,
                "cypher_min_max",
                vec![agg, lit_int(is_max)],
            ))
        }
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
                Expression::PatternPredicate { .. }
                | Expression::PatternSubquery { .. }
                | Expression::QuerySubquery { .. } => lower_expr(&arg.value, scope),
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
        "shortestpath" | "allshortestpaths" | "shortest_path" | "all_shortest_paths" => {
            lower_shortest_path_call(&lc, arguments, scope)
        }
        "cosine_distance" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog("cosine_distance() requires 2 arguments"));
            }
            let b = fn_call("vector", vec![args.remove(1)]);
            let a = fn_call("vector", vec![args.remove(0)]);
            Ok(fn_call("vector_distance_cos", vec![a, b]))
        }
        "l2_distance" | "vector_distance" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog(format!("{fn_name}() requires 2 arguments")));
            }
            let b = fn_call("vector", vec![args.remove(1)]);
            let a = fn_call("vector", vec![args.remove(0)]);
            Ok(fn_call("vector_distance_l2", vec![a, b]))
        }
        "vector_similarity" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog("vector_similarity() requires 2 arguments"));
            }
            let b = fn_call("vector", vec![args.remove(1)]);
            let a = fn_call("vector", vec![args.remove(0)]);
            Ok(bin(
                lit_real(1.0),
                ast::Operator::Subtract,
                fn_call("vector_distance_cos", vec![a, b]),
            ))
        }
        "inner_product" | "vector_dot" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog(format!("{fn_name}() requires 2 arguments")));
            }
            let b = fn_call("vector", vec![args.remove(1)]);
            let a = fn_call("vector", vec![args.remove(0)]);
            Ok(crate::lower::ast_builder::unary(
                ast::UnaryOperator::Negative,
                fn_call("vector_distance_dot", vec![a, b]),
            ))
        }
        "subvector" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 3 {
                return Err(Error::catalog("subvector() requires 3 arguments"));
            }
            let count = args.remove(2);
            let start_1based = args.remove(1);
            let vec_expr = fn_call("vector", vec![args.remove(0)]);
            let start_0 = bin(start_1based, ast::Operator::Subtract, lit_int(1));
            let end_0 = bin(start_0.clone(), ast::Operator::Add, count);
            Ok(fn_call(
                "vector_extract",
                vec![fn_call("vector_slice", vec![vec_expr, start_0, end_0])],
            ))
        }
        "l1_distance" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 2 {
                return Err(Error::catalog("l1_distance() requires 2 arguments"));
            }
            let b = args.remove(1);
            let a = args.remove(0);
            Ok(scope.cypher_call(
                FUNC_CYPHER_VECTOR_OP,
                "cypher_vector_op",
                vec![lit_text("l1_distance"), a, b],
            ))
        }
        "vector_dims" | "vector_norm" | "l2_normalize" | "binary_quantize" => {
            let mut args = lower_args(arguments, scope)?;
            if args.len() != 1 {
                return Err(Error::catalog(format!("{fn_name}() requires 1 argument")));
            }
            let op_name = match lc.as_str() {
                "vector_dims" => "dims",
                "vector_norm" => "norm",
                other => other,
            };
            Ok(scope.cypher_call(
                FUNC_CYPHER_VECTOR_OP,
                "cypher_vector_op",
                vec![lit_text(op_name), args.remove(0)],
            ))
        }
        _ => {
            let lowered = lower_args(arguments, scope)?;
            Ok(fn_call_with_distinct(fn_name, lowered, distinct))
        }
    }
}

fn lower_shortest_path_call(
    lc: &str,
    arguments: &[Spanned<Expression>],
    scope: &mut ExprScope<'_>,
) -> Result<Box<ast::Expr>> {
    let graph = scope
        .graph
        .ok_or_else(|| Error::not_supported("shortestPath requires an active graph context"))?;
    let graph_id = graph.id.get() as i64;
    let is_all = lc == "allshortestpaths" || lc == "all_shortest_paths";
    let mode = if is_all { 2_i64 } else { 1_i64 };

    let (start_expr, end_expr, rel_type_expr, from_role, to_role, symmetric, min_hops, max_hops) =
        if let Some(Spanned {
            value: Expression::PatternPredicate { path },
            ..
        }) = arguments.first()
        {
            let Some((rel, end_pat)) = path.steps.first() else {
                return Err(Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "shortestPath pattern requires a relationship",
                ));
            };
            let start_var = path.start.variable.as_ref().ok_or_else(|| {
                Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "shortestPath() start node must reference a bound variable",
                )
            })?;
            let end_var = end_pat.variable.as_ref().ok_or_else(|| {
                Error::cypher(
                    crate::error::STATUS_SYNTAX_ERROR,
                    "shortestPath() end node must reference a bound variable",
                )
            })?;
            let start_e = lower_expr(&Expression::Variable(start_var.value.clone()), scope)?;
            let end_e = lower_expr(&Expression::Variable(end_var.value.clone()), scope)?;
            let (fr, tr, sym) = match rel.direction {
                turso_graph_cypher::Direction::Outgoing => (
                    crate::snapshot::DEFAULT_START_ROLE_ID,
                    crate::snapshot::DEFAULT_END_ROLE_ID,
                    0_i64,
                ),
                turso_graph_cypher::Direction::Incoming => (
                    crate::snapshot::DEFAULT_END_ROLE_ID,
                    crate::snapshot::DEFAULT_START_ROLE_ID,
                    0_i64,
                ),
                turso_graph_cypher::Direction::Both => (
                    crate::snapshot::DEFAULT_START_ROLE_ID,
                    crate::snapshot::DEFAULT_END_ROLE_ID,
                    1_i64,
                ),
            };
            let (min_h, max_h) = match &rel.range {
                Some(r) => (
                    i64::from(r.value.min.unwrap_or(1)),
                    i64::from(r.value.max.unwrap_or(64)),
                ),
                None => (1_i64, 1_i64),
            };
            let rt_e = if rel.types.is_empty() {
                lit_null()
            } else if rel.types.len() == 1 {
                lit_text(&rel.types[0].value)
            } else {
                let names: Vec<&str> = rel.types.iter().map(|t| t.value.as_str()).collect();
                lit_text(&serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned()))
            };
            (start_e, end_e, rt_e, fr, tr, sym, min_h, max_h)
        } else if arguments.len() >= 2 {
            let start_e = lower_expr(&arguments[0].value, scope)?;
            let end_e = lower_expr(&arguments[1].value, scope)?;
            let rt_e = if let Some(arg2) = arguments.get(2) {
                lower_expr(&arg2.value, scope)?
            } else {
                lit_null()
            };
            (
                start_e,
                end_e,
                rt_e,
                crate::snapshot::DEFAULT_START_ROLE_ID,
                crate::snapshot::DEFAULT_END_ROLE_ID,
                0_i64,
                0_i64,
                64_i64,
            )
        } else {
            return Err(Error::cypher(
                crate::error::STATUS_SYNTAX_ERROR,
                format!("{lc}() expects a path pattern or (startNode, endNode[, relTypes])"),
            ));
        };

    let ge_alias = scope.fresh_alias("sp");
    let ge_tbl = table_call(
        crate::vtab::GRAPH_EXPAND_VTAB_NAME,
        vec![
            lit_int(graph_id),
            start_expr,
            rel_type_expr,
            lit_int(i64::from(from_role)),
            lit_int(i64::from(to_role)),
            lit_int(symmetric),
            lit_int(min_hops),
            lit_int(max_hops),
            end_expr,
            lit_int(mode),
        ],
        Some(&ge_alias),
    );
    let path_obj = fn_call(
        "json_object",
        vec![
            lit_text("nodes"),
            fn_call("json", vec![qual(&ge_alias, "path_nodes")]),
            lit_text("relationships"),
            fn_call("json", vec![qual(&ge_alias, "path_rels")]),
        ],
    );
    let from = Some(ast::FromClause {
        select: ge_tbl,
        joins: Vec::new(),
    });
    if is_all {
        let sel = select_from_one(
            None,
            one_select(
                false,
                vec![result_col(
                    fn_call("json_group_array", vec![path_obj]),
                    None,
                )],
                from,
                None,
                None,
            ),
            Vec::new(),
            None,
        );
        Ok(fn_call("coalesce", vec![subquery(sel), lit_text("[]")]))
    } else {
        let sel = select_from_one(
            None,
            one_select(false, vec![result_col(path_obj, None)], from, None, None),
            Vec::new(),
            Some(ast::Limit {
                expr: lit_int(1),
                offset: None,
            }),
        );
        Ok(subquery(sel))
    }
}
