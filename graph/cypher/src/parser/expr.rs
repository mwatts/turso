//! Expression walkers (precedence chains, postfix access, comprehensions, literals).

use pest::iterators::Pair;

use crate::{
    BinaryOperator, Expression, Literal, MapProjectionItem, PathPattern, QuantifierKind, Span,
    Spanned, UnaryOperator,
};

use super::clause::walk_where;
use super::pattern::{walk_node, walk_path, walk_pattern, walk_relationship};
use super::{
    identifier_text, only_child, pair_span, parse_f64, parse_i64, parse_radix, parse_string,
    unexpected, walk_identifier, ParseError, ParsedProperties, Rule,
};

pub(super) fn walk_expression(pair: Pair<'_, Rule>) -> Result<Spanned<Expression>, ParseError> {
    let span = pair_span(&pair);
    let value = match pair.as_rule() {
        Rule::expression
        | Rule::or_expression
        | Rule::xor_expression
        | Rule::and_expression
        | Rule::additive_expression
        | Rule::multiplicative_expression
        | Rule::json_expression => walk_binary(pair)?,
        Rule::power_expression => walk_binary_right(pair)?,
        Rule::unary_expression | Rule::json_rhs => walk_unary(pair)?,
        Rule::comparison_expression => walk_comparison(pair)?,
        Rule::not_expression => walk_not(pair)?,
        Rule::predicate_expression => walk_predicate(pair)?,
        Rule::postfix_expression => walk_postfix(pair)?,
        Rule::primary_expression => return walk_expression(only_child(pair)?),
        Rule::literal => return walk_expression(only_child(pair)?),
        Rule::integer => Expression::Literal(Literal::Integer(parse_i64(&pair)?)),
        Rule::hex_integer => Expression::Literal(Literal::Integer(parse_radix(&pair, 16)?)),
        Rule::octal_integer => Expression::Literal(Literal::Integer(parse_radix(&pair, 8)?)),
        Rule::real => Expression::Literal(Literal::Real(parse_f64(&pair)?)),
        Rule::string => Expression::Literal(Literal::Text(parse_string(&pair)?)),
        Rule::TRUE => Expression::Literal(Literal::Boolean(true)),
        Rule::FALSE => Expression::Literal(Literal::Boolean(false)),
        Rule::NULL => Expression::Literal(Literal::Null),
        Rule::identifier => Expression::Variable(identifier_text(pair.as_str())),
        Rule::parameter => Expression::Parameter(pair.as_str()[1..].to_owned()),
        Rule::typed_temporal_literal => walk_typed_temporal_literal(pair)?,
        Rule::function_call => walk_function(pair)?,
        Rule::case_expression => walk_case(pair)?,
        Rule::quantifier_expression => walk_quantifier(pair)?,
        Rule::reduce_expression => walk_reduce(pair)?,
        Rule::pattern_comprehension => walk_pattern_comprehension(pair)?,
        Rule::list_comprehension => walk_list_comprehension(pair)?,
        Rule::map_projection => walk_map_projection(pair)?,
        Rule::pattern_subquery => walk_pattern_subquery(pair)?,
        Rule::pattern_predicate => walk_pattern_predicate(pair)?,
        Rule::list_literal => Expression::List(
            pair.into_inner()
                .filter(|item| item.as_rule() == Rule::expression_list)
                .flat_map(Pair::into_inner)
                .map(walk_expression)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Rule::map_literal => Expression::Map(walk_map(pair)?),
        rule => return Err(unexpected(&pair, "expression", rule)),
    };
    Ok(Spanned::new(value, span))
}

fn walk_binary(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    let mut left = walk_expression(first)?;
    while let Some(operator) = inner.next() {
        let right = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "operator has no right operand"))?;
        let right = walk_expression(right)?;
        let combined_span = Span::new(left.span.start, right.span.end);
        left = Spanned::new(
            Expression::Binary {
                left: Box::new(left),
                operator: binary_operator(&operator)?,
                right: Box::new(right),
            },
            combined_span,
        );
    }
    Ok(left.value)
}

/// Exponentiation is right-associative: `2^3^2` is `2^(3^2)`, unlike the
/// left fold used for the other arithmetic chains.
fn walk_binary_right(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    let mut operands = vec![walk_expression(first)?];
    let mut operators = Vec::new();
    while let Some(operator) = inner.next() {
        let right = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "operator has no right operand"))?;
        operators.push(binary_operator(&operator)?);
        operands.push(walk_expression(right)?);
    }
    let mut result = operands
        .pop()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    while let Some(operator) = operators.pop() {
        let left = operands
            .pop()
            .ok_or_else(|| ParseError::at(span, "operator has no left operand"))?;
        let combined_span = Span::new(left.span.start, result.span.end);
        result = Spanned::new(
            Expression::Binary {
                left: Box::new(left),
                operator,
                right: Box::new(result),
            },
            combined_span,
        );
    }
    Ok(result.value)
}

/// Comparison chains are pairwise conjunctions in Cypher:
/// `a <= x <= c` means `a <= x AND x <= c`, not `(a <= x) <= c`.
fn walk_comparison(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let first = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no operand"))?;
    let mut operands = vec![walk_expression(first)?];
    let mut operators = Vec::new();
    while let Some(operator) = inner.next() {
        let right = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "operator has no right operand"))?;
        operators.push(binary_operator(&operator)?);
        operands.push(walk_expression(right)?);
    }
    let mut result: Option<Spanned<Expression>> = None;
    for (index, operator) in operators.iter().enumerate() {
        let left = operands[index].clone();
        let right = operands[index + 1].clone();
        let pair_span = Span::new(left.span.start, right.span.end);
        let comparison = Spanned::new(
            Expression::Binary {
                left: Box::new(left),
                operator: *operator,
                right: Box::new(right),
            },
            pair_span,
        );
        result = Some(match result {
            None => comparison,
            Some(accumulated) => {
                let combined = Span::new(accumulated.span.start, comparison.span.end);
                Spanned::new(
                    Expression::Binary {
                        left: Box::new(accumulated),
                        operator: BinaryOperator::And,
                        right: Box::new(comparison),
                    },
                    combined,
                )
            }
        });
    }
    Ok(result
        .unwrap_or_else(|| operands.into_iter().next().expect("first operand exists"))
        .value)
}

fn binary_operator(pair: &Pair<'_, Rule>) -> Result<BinaryOperator, ParseError> {
    match pair.as_str().to_ascii_lowercase().as_str() {
        "or" => Ok(BinaryOperator::Or),
        "xor" => Ok(BinaryOperator::Xor),
        "and" => Ok(BinaryOperator::And),
        "=" => Ok(BinaryOperator::Equal),
        "->" => Ok(BinaryOperator::JsonGet),
        "->>" => Ok(BinaryOperator::JsonGetText),
        "#>" => Ok(BinaryOperator::JsonPath),
        "#>>" => Ok(BinaryOperator::JsonPathText),
        "?" => Ok(BinaryOperator::JsonExists),
        "?|" => Ok(BinaryOperator::JsonExistsAny),
        "?&" => Ok(BinaryOperator::JsonExistsAll),
        "@>" => Ok(BinaryOperator::JsonContains),
        "<@" => Ok(BinaryOperator::JsonContainedBy),
        "<->" => Ok(BinaryOperator::VectorL2),
        "<=>" => Ok(BinaryOperator::VectorCosine),
        "<#>" => Ok(BinaryOperator::VectorInnerProduct),
        "<>" | "!=" => Ok(BinaryOperator::NotEqual),
        "<" => Ok(BinaryOperator::Less),
        "<=" => Ok(BinaryOperator::LessOrEqual),
        ">" => Ok(BinaryOperator::Greater),
        ">=" => Ok(BinaryOperator::GreaterOrEqual),
        "in" => Ok(BinaryOperator::In),
        "||" => Ok(BinaryOperator::Concat),
        "+" => Ok(BinaryOperator::Add),
        "-" => Ok(BinaryOperator::Subtract),
        "*" => Ok(BinaryOperator::Multiply),
        "/" => Ok(BinaryOperator::Divide),
        "%" => Ok(BinaryOperator::Modulo),
        "^" => Ok(BinaryOperator::Power),
        _ => Err(ParseError::at(
            pair_span(pair),
            "unsupported binary operator",
        )),
    }
}

fn walk_not(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut negations = 0usize;
    let mut operand = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::not_op => negations += 1,
            _ => operand = Some(walk_expression(child)?),
        }
    }
    let operand = operand.ok_or_else(|| ParseError::at(span, "NOT has no operand"))?;
    let mut expression = operand;
    for _ in 0..negations {
        expression = Spanned::new(
            Expression::Unary {
                operator: UnaryOperator::Not,
                operand: Box::new(expression),
            },
            span,
        );
    }
    Ok(expression.value)
}

fn walk_pattern_subquery(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut count = false;
    let mut paths = None;
    let mut predicate = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::subquery_kind => {
                count = child.as_str().eq_ignore_ascii_case("count");
            }
            Rule::pattern => paths = Some(walk_pattern(child)?),
            Rule::where_clause => predicate = Some(Box::new(walk_where(child)?)),
            _ => {}
        }
    }
    Ok(Expression::PatternSubquery {
        count,
        paths: paths.ok_or_else(|| ParseError::at(span, "pattern subquery has no pattern"))?,
        predicate,
    })
}

fn walk_pattern_predicate(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut nodes = Vec::new();
    let mut relationships = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::node_pattern => nodes.push(walk_node(child)?),
            Rule::relationship_pattern => relationships.push(walk_relationship(child)?),
            _ => {}
        }
    }
    let mut nodes = nodes.into_iter();
    let start = nodes
        .next()
        .ok_or_else(|| ParseError::at(span, "pattern predicate has no start node"))?;
    let steps = relationships.into_iter().zip(nodes).collect();
    Ok(Expression::PatternPredicate {
        path: Box::new(PathPattern {
            variable: None,
            shortest_path: None,
            start,
            steps,
            span,
        }),
    })
}

fn walk_reduce(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut identifiers = Vec::new();
    let mut expressions = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => identifiers.push(walk_identifier(child)),
            Rule::expression => expressions.push(walk_expression(child)?),
            _ => {}
        }
    }
    let mut identifiers = identifiers.into_iter();
    let mut expressions = expressions.into_iter();
    let (Some(accumulator), Some(variable)) = (identifiers.next(), identifiers.next()) else {
        return Err(ParseError::at(span, "reduce is missing its variables"));
    };
    let (Some(initial), Some(list), Some(expression)) =
        (expressions.next(), expressions.next(), expressions.next())
    else {
        return Err(ParseError::at(span, "reduce is missing its expressions"));
    };
    Ok(Expression::Reduce {
        accumulator,
        initial: Box::new(initial),
        variable,
        list: Box::new(list),
        expression: Box::new(expression),
    })
}

fn walk_quantifier(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut kind = None;
    let mut variable = None;
    let mut expressions = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::quantifier_kind => {
                kind = Some(match child.as_str().to_ascii_lowercase().as_str() {
                    "all" => QuantifierKind::All,
                    "any" => QuantifierKind::Any,
                    "none" => QuantifierKind::None,
                    _ => QuantifierKind::Single,
                });
            }
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::expression => expressions.push(walk_expression(child)?),
            _ => {}
        }
    }
    let kind = kind.ok_or_else(|| ParseError::at(span, "quantifier has no kind"))?;
    let variable = variable.ok_or_else(|| ParseError::at(span, "quantifier has no variable"))?;
    let mut expressions = expressions.into_iter();
    let list = expressions
        .next()
        .ok_or_else(|| ParseError::at(span, "quantifier has no list"))?;
    let predicate = expressions
        .next()
        .ok_or_else(|| ParseError::at(span, "quantifier has no predicate"))?;
    Ok(Expression::Quantifier {
        kind,
        variable,
        list: Box::new(list),
        predicate: Box::new(predicate),
    })
}

fn walk_pattern_comprehension(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut path = None;
    let mut predicate = None;
    let mut projection = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::pattern_comp_path => path = Some(walk_path(child)?),
            Rule::where_clause => predicate = Some(Box::new(walk_where(child)?)),
            Rule::expression => projection = Some(Box::new(walk_expression(child)?)),
            _ => {}
        }
    }
    Ok(Expression::PatternComprehension {
        path: Box::new(
            path.ok_or_else(|| ParseError::at(span, "pattern comprehension has no path"))?,
        ),
        predicate,
        projection: projection
            .ok_or_else(|| ParseError::at(span, "pattern comprehension has no projection"))?,
    })
}

fn walk_map_projection(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut variable = None;
    let mut items = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::map_projection_item => {
                let inner = only_child(child)?;
                let item_span = pair_span(&inner);
                let item = match inner.as_rule() {
                    Rule::map_projection_all => MapProjectionItem::AllProperties(item_span),
                    Rule::map_projection_property => {
                        let prop = inner
                            .into_inner()
                            .find(|c| {
                                matches!(c.as_rule(), Rule::alias_identifier | Rule::identifier)
                            })
                            .ok_or_else(|| {
                                ParseError::at(item_span, "map projection property has no name")
                            })?;
                        MapProjectionItem::Property(walk_identifier(prop))
                    }
                    Rule::map_projection_literal => {
                        let mut parts = inner.into_inner();
                        let key = parts.next().ok_or_else(|| {
                            ParseError::at(item_span, "map projection literal has no key")
                        })?;
                        let value = parts.next().ok_or_else(|| {
                            ParseError::at(item_span, "map projection literal has no value")
                        })?;
                        MapProjectionItem::Literal {
                            key: walk_identifier(key),
                            value: walk_expression(value)?,
                        }
                    }
                    Rule::map_projection_variable => {
                        let var = only_child(inner)?;
                        MapProjectionItem::Variable(walk_identifier(var))
                    }
                    rule => return Err(unexpected(&inner, "map projection item", rule)),
                };
                items.push(item);
            }
            _ => {}
        }
    }
    Ok(Expression::MapProjection {
        variable: variable.ok_or_else(|| ParseError::at(span, "map projection has no variable"))?,
        items,
    })
}

fn walk_list_comprehension(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut variable = None;
    let mut list = None;
    let mut predicate = None;
    let mut map = None;
    let mut after_where = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::WHERE => after_where = true,
            Rule::expression => {
                let expression = walk_expression(child)?;
                if list.is_none() {
                    list = Some(expression);
                } else if after_where && predicate.is_none() {
                    predicate = Some(Box::new(expression));
                } else {
                    map = Some(Box::new(expression));
                }
            }
            _ => {}
        }
    }
    let variable =
        variable.ok_or_else(|| ParseError::at(span, "list comprehension has no variable"))?;
    let list = list.ok_or_else(|| ParseError::at(span, "list comprehension has no list"))?;
    Ok(Expression::ListComprehension {
        variable,
        list: Box::new(list),
        predicate,
        map,
    })
}

fn walk_case(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut subject = None;
    let mut branches = Vec::new();
    let mut default = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::case_subject => {
                let expression = child
                    .into_inner()
                    .find(|item| item.as_rule() == Rule::expression)
                    .ok_or_else(|| ParseError::at(span, "CASE subject has no expression"))?;
                subject = Some(Box::new(walk_expression(expression)?));
            }
            Rule::when_clause => {
                let clause_span = pair_span(&child);
                let mut expressions = child
                    .into_inner()
                    .filter(|item| item.as_rule() == Rule::expression);
                let condition = expressions
                    .next()
                    .ok_or_else(|| ParseError::at(clause_span, "WHEN has no condition"))?;
                let result = expressions
                    .next()
                    .ok_or_else(|| ParseError::at(clause_span, "WHEN has no THEN result"))?;
                branches.push((walk_expression(condition)?, walk_expression(result)?));
            }
            Rule::case_else => {
                let expression = child
                    .into_inner()
                    .find(|item| item.as_rule() == Rule::expression)
                    .ok_or_else(|| ParseError::at(span, "ELSE has no expression"))?;
                default = Some(Box::new(walk_expression(expression)?));
            }
            _ => {}
        }
    }
    Ok(Expression::Case {
        subject,
        branches,
        default,
    })
}

fn walk_predicate(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let base = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "predicate has no operand"))?;
    let mut left = walk_expression(base)?;
    for suffix in inner {
        let suffix_span = pair_span(&suffix);
        let combined = Span::new(left.span.start, suffix_span.end);
        let suffix = only_child(suffix)?;
        let value = match suffix.as_rule() {
            Rule::in_suffix
            | Rule::starts_suffix
            | Rule::ends_suffix
            | Rule::contains_suffix
            | Rule::regex_suffix => {
                let rule = suffix.as_rule();
                let operator = match rule {
                    Rule::in_suffix => BinaryOperator::In,
                    Rule::starts_suffix => BinaryOperator::StartsWith,
                    Rule::ends_suffix => BinaryOperator::EndsWith,
                    Rule::regex_suffix => BinaryOperator::RegexMatch,
                    _ => BinaryOperator::Contains,
                };
                let right = suffix
                    .into_inner()
                    .find(|item| item.as_rule() == Rule::additive_expression)
                    .ok_or_else(|| ParseError::at(suffix_span, "predicate has no right operand"))?;
                Expression::Binary {
                    left: Box::new(left),
                    operator,
                    right: Box::new(walk_expression(right)?),
                }
            }
            Rule::null_suffix => {
                let negated = suffix
                    .into_inner()
                    .any(|item| item.as_rule() == Rule::not_op);
                Expression::Unary {
                    operator: if negated {
                        UnaryOperator::IsNotNull
                    } else {
                        UnaryOperator::IsNull
                    },
                    operand: Box::new(left),
                }
            }
            Rule::label_suffix => {
                let labels = suffix
                    .into_inner()
                    .flat_map(Pair::into_inner)
                    .filter(|item| {
                        matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier)
                    })
                    .map(walk_identifier)
                    .collect::<Vec<_>>();
                Expression::HasLabels {
                    operand: Box::new(left),
                    labels,
                }
            }
            rule => return Err(unexpected(&suffix, "predicate suffix", rule)),
        };
        left = Spanned::new(value, combined);
    }
    Ok(left.value)
}

fn walk_postfix(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let primary = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "expression has no value"))?;
    let mut expression = walk_expression(primary)?;
    for suffix in inner {
        let suffix_span = pair_span(&suffix);
        let combined = Span::new(expression.span.start, suffix_span.end);
        let suffix = only_child(suffix)?;
        let value = match suffix.as_rule() {
            Rule::property_suffix => {
                let name = suffix
                    .into_inner()
                    .next()
                    .ok_or_else(|| ParseError::at(span, "property access has no name"))?;
                Expression::Property {
                    entity: Box::new(expression),
                    name: walk_identifier(name),
                }
            }
            Rule::index_suffix => walk_index_suffix(suffix, expression)?,
            Rule::cast_suffix => {
                let name = suffix
                    .into_inner()
                    .find(|item| {
                        matches!(item.as_rule(), Rule::identifier | Rule::alias_identifier)
                    })
                    .ok_or_else(|| ParseError::at(suffix_span, "cast has no type name"))?;
                Expression::Cast {
                    operand: Box::new(expression),
                    type_name: walk_identifier(name),
                }
            }
            Rule::call_suffix => walk_call_suffix(suffix, expression, combined)?,
            rule => return Err(unexpected(&suffix, "postfix suffix", rule)),
        };
        expression = Spanned::new(value, combined);
    }
    Ok(expression.value)
}

fn walk_index_suffix(
    suffix: Pair<'_, Rule>,
    base: Spanned<Expression>,
) -> Result<Expression, ParseError> {
    let mut leading_dotdot = false;
    let mut saw_dotdot = false;
    let mut first = None;
    let mut second = None;
    for item in suffix.into_inner() {
        match item.as_rule() {
            Rule::dotdot => {
                if first.is_none() {
                    leading_dotdot = true;
                }
                saw_dotdot = true;
            }
            Rule::expression => {
                let expression = walk_expression(item)?;
                if first.is_none() {
                    first = Some(Box::new(expression));
                } else {
                    second = Some(Box::new(expression));
                }
            }
            _ => {}
        }
    }
    Ok(if leading_dotdot {
        Expression::Slice {
            base: Box::new(base),
            from: None,
            to: first,
        }
    } else if saw_dotdot {
        Expression::Slice {
            base: Box::new(base),
            from: first,
            to: second,
        }
    } else {
        let index = first.expect("grammar guarantees an index expression");
        Expression::Index {
            base: Box::new(base),
            index,
        }
    })
}

fn walk_call_suffix(
    suffix: Pair<'_, Rule>,
    target: Spanned<Expression>,
    span: Span,
) -> Result<Expression, ParseError> {
    let name = qualified_call_name(&target).ok_or_else(|| {
        ParseError::at(
            span,
            "call target is not a plain or namespaced function name",
        )
    })?;
    let distinct = suffix
        .clone()
        .into_inner()
        .any(|item| item.as_rule() == Rule::DISTINCT);
    let arguments = suffix
        .into_inner()
        .filter(|item| item.as_rule() == Rule::expression_list)
        .flat_map(Pair::into_inner)
        .map(walk_expression)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Expression::Function {
        name: Spanned::new(name, target.span),
        arguments,
        distinct,
        star: false,
    })
}

fn qualified_call_name(target: &Spanned<Expression>) -> Option<String> {
    match &target.value {
        Expression::Variable(name) => Some(name.clone()),
        Expression::Property { entity, name } => {
            Some(format!("{}.{}", qualified_call_name(entity)?, name.value))
        }
        _ => None,
    }
}

fn walk_unary(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut signs = Vec::new();
    let mut operand_pair = None;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::unary_sign => signs.push((child.as_str() == "-", pair_span(&child))),
            _ => operand_pair = Some(child),
        }
    }
    let operand_pair = operand_pair.ok_or_else(|| ParseError::at(span, "unary has no operand"))?;
    if signs.is_empty() {
        return Ok(walk_expression(operand_pair)?.value);
    }
    // Fold a single leading `-` directly into a numeric literal so `-9223372036854775808`
    // (`i64::MIN`) and negative literal AST consumers work without overflow.
    if signs.len() == 1 && signs[0].0 {
        if let Some(lit) = try_walk_negated_numeric(&operand_pair, span)? {
            return Ok(Expression::Literal(lit));
        }
    }
    let mut expr = walk_expression(operand_pair)?;
    for (is_neg, sign_span) in signs.into_iter().rev() {
        let combined = Span::new(sign_span.start, expr.span.end);
        expr = Spanned::new(
            Expression::Unary {
                operator: if is_neg {
                    UnaryOperator::Negate
                } else {
                    UnaryOperator::Plus
                },
                operand: Box::new(expr),
            },
            combined,
        );
    }
    Ok(expr.value)
}

fn try_walk_negated_numeric(
    json_pair: &Pair<'_, Rule>,
    full_span: Span,
) -> Result<Option<Literal>, ParseError> {
    let mut cur = json_pair.clone();
    loop {
        let children: Vec<_> = cur.clone().into_inner().collect();
        match cur.as_rule() {
            Rule::json_expression | Rule::postfix_expression => {
                if children.len() != 1 {
                    return Ok(None);
                }
                cur = children.into_iter().next().expect("len 1");
            }
            Rule::primary_expression | Rule::literal => {
                if children.len() != 1 {
                    return Ok(None);
                }
                cur = children.into_iter().next().expect("len 1");
            }
            Rule::integer => {
                let text = format!("-{}", cur.as_str().replace('_', ""));
                let val: i64 = text.parse().map_err(|_| {
                    ParseError::at(
                        full_span,
                        "integer literal is outside the supported i64 range",
                    )
                })?;
                return Ok(Some(Literal::Integer(val)));
            }
            Rule::hex_integer | Rule::octal_integer => {
                let radix = if cur.as_rule() == Rule::hex_integer {
                    16
                } else {
                    8
                };
                let digits = &cur.as_str()[2..];
                let val = i64::from_str_radix(&format!("-{digits}"), radix).map_err(|_| {
                    ParseError::at(
                        full_span,
                        "integer literal is outside the supported i64 range",
                    )
                })?;
                return Ok(Some(Literal::Integer(val)));
            }
            Rule::real => {
                let text = format!("-{}", cur.as_str());
                let val: f64 = text
                    .parse()
                    .map_err(|_| ParseError::at(full_span, "invalid floating-point literal"))?;
                return Ok(Some(Literal::Real(val)));
            }
            _ => return Ok(None),
        }
    }
}

fn walk_typed_temporal_literal(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let kind_pair = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "temporal literal has no kind"))?;
    let str_pair = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "temporal literal has no string"))?;
    let name = Spanned::new(
        kind_pair.as_str().to_ascii_lowercase(),
        pair_span(&kind_pair),
    );
    let arg_span = pair_span(&str_pair);
    let arg = Spanned::new(
        Expression::Literal(Literal::Text(parse_string(&str_pair)?)),
        arg_span,
    );
    Ok(Expression::Function {
        name,
        arguments: vec![arg],
        distinct: false,
        star: false,
    })
}

fn walk_function(pair: Pair<'_, Rule>) -> Result<Expression, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "function has no name"))?;
    let name = walk_identifier(name);
    let mut distinct = false;
    let mut star = false;
    let mut arguments = Vec::new();
    for item in inner {
        match item.as_rule() {
            Rule::DISTINCT => distinct = true,
            Rule::star_argument => star = true,
            Rule::expression_list => {
                arguments = item
                    .into_inner()
                    .map(walk_expression)
                    .collect::<Result<Vec<_>, _>>()?;
            }
            _ => {}
        }
    }
    Ok(Expression::Function {
        name,
        star,
        arguments,
        distinct,
    })
}

pub(super) fn walk_map(pair: Pair<'_, Rule>) -> Result<ParsedProperties, ParseError> {
    pair.into_inner()
        .map(|entry| {
            let span = pair_span(&entry);
            let mut inner = entry.into_inner();
            let name = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "map entry has no name"))?;
            let value = inner
                .next()
                .ok_or_else(|| ParseError::at(span, "map entry has no value"))?;
            Ok((walk_identifier(name), walk_expression(value)?))
        })
        .collect()
}
