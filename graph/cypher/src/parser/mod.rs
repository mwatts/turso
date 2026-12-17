//! Parse the supported Cypher read-query slice into source-oriented syntax.
//!
//! Source: <https://github.com/rustic-ai/uni-db>
//! Revision: 0812a496c62769b67cf688930750ae384e3de68d
//! Path: crates/uni-cypher/src/grammar/walker.rs
//! License: Apache-2.0
//! Adaptation: structural-adaptation
//! Changes: Replaced Uni AST and error types, reduced the supported syntax,
//! and retained only a source-AST walker with byte-span diagnostics.

use pest::{error::InputLocation, iterators::Pair, Parser};
use pest_derive::Parser;
use thiserror::Error;

use crate::{Expression, Query, Span, Spanned, UnionBranch};

#[derive(Parser)]
#[grammar = "cypher.pest"]
pub(super) struct CypherParser;

pub(super) type ParsedProperties = Vec<(Spanned<String>, Spanned<Expression>)>;

#[derive(Clone, Debug, Error, Eq, PartialEq)]
#[error("{message} at byte {span_start}..{span_end}")]
pub struct ParseError {
    pub message: String,
    pub span_start: usize,
    pub span_end: usize,
}

impl ParseError {
    pub(super) fn at(span: Span, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            span_start: span.start,
            span_end: span.end,
        }
    }

    pub const fn span(&self) -> Span {
        Span::new(self.span_start, self.span_end)
    }
}

pub fn parse(source: &str) -> Result<Query, ParseError> {
    let mut pairs = CypherParser::parse(Rule::query, source).map_err(parse_error)?;
    let query = pairs
        .next()
        .ok_or_else(|| ParseError::at(Span::new(0, 0), "empty query"))?;
    walk_query(query)
}

pub(super) fn parse_error(error: pest::error::Error<Rule>) -> ParseError {
    let span = match error.location {
        InputLocation::Pos(position) => Span::new(position, position),
        InputLocation::Span((start, end)) => Span::new(start, end),
    };
    ParseError::at(span, error.variant.message())
}

pub(super) fn walk_query(pair: Pair<'_, Rule>) -> Result<Query, ParseError> {
    let span = pair_span(&pair);
    let mut clauses = Vec::new();
    let mut unions = Vec::new();
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::clause => clauses.push(walk_clause(child)?),
            Rule::union_branch => {
                let branch_span = pair_span(&child);
                let all = child
                    .clone()
                    .into_inner()
                    .any(|item| item.as_rule() == Rule::ALL);
                let branch_clauses = child
                    .into_inner()
                    .filter(|item| item.as_rule() == Rule::clause)
                    .map(walk_clause)
                    .collect::<Result<Vec<_>, _>>()?;
                unions.push(UnionBranch {
                    all,
                    clauses: branch_clauses,
                    span: branch_span,
                });
            }
            _ => {}
        }
    }
    Ok(Query {
        clauses,
        unions,
        span,
    })
}

mod clause;
mod ddl;
mod expr;
mod pattern;
#[cfg(test)]
mod tests;

use clause::walk_clause;
pub use ddl::parse_ddl;

pub(super) fn walk_identifier(pair: Pair<'_, Rule>) -> Spanned<String> {
    let span = pair_span(&pair);
    Spanned::new(identifier_text(pair.as_str()), span)
}

pub(super) fn identifier_text(text: &str) -> String {
    text.strip_prefix('`')
        .and_then(|value| value.strip_suffix('`'))
        .unwrap_or(text)
        .replace("``", "`")
}

pub(super) fn parse_i64(pair: &Pair<'_, Rule>) -> Result<i64, ParseError> {
    pair.as_str().replace('_', "").parse().map_err(|_| {
        ParseError::at(
            pair_span(pair),
            "integer literal is outside the supported i64 range",
        )
    })
}

pub(super) fn parse_radix(pair: &Pair<'_, Rule>, radix: u32) -> Result<i64, ParseError> {
    let text = pair.as_str();
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let digits = &body[2..];
    i64::from_str_radix(
        &format!("{}{digits}", if negative { "-" } else { "" }),
        radix,
    )
    .map_err(|_| {
        ParseError::at(
            pair_span(pair),
            "integer literal is outside the supported i64 range",
        )
    })
}

pub(super) fn parse_f64(pair: &Pair<'_, Rule>) -> Result<f64, ParseError> {
    pair.as_str()
        .parse()
        .map_err(|_| ParseError::at(pair_span(pair), "invalid real literal"))
}

pub(super) fn parse_string(pair: &Pair<'_, Rule>) -> Result<String, ParseError> {
    let text = pair.as_str();
    let (body, quote) = match text
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        Some(body) => (body, '"'),
        None => (
            text.strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
                .unwrap_or(text),
            '\'',
        ),
    };
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            // The grammar only admits bare quotes as doubled pairs; fold.
            c if c == quote => {
                chars.next();
                out.push(quote);
            }
            '\\' => {
                let escape = chars.next().ok_or_else(|| {
                    ParseError::at(pair_span(pair), "unterminated escape in string literal")
                })?;
                match escape {
                    '\\' | '\'' | '"' => out.push(escape),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let digits: String = chars.by_ref().take(4).collect();
                        let value = (digits.len() == 4)
                            .then(|| u32::from_str_radix(&digits, 16).ok())
                            .flatten()
                            .and_then(char::from_u32)
                            .ok_or_else(|| {
                                ParseError::at(
                                    pair_span(pair),
                                    format!(
                                        "invalid unicode escape `\\u{digits}` in string literal"
                                    ),
                                )
                            })?;
                        out.push(value);
                    }
                    other => {
                        return Err(ParseError::at(
                            pair_span(pair),
                            format!("unsupported escape `\\{other}` in string literal"),
                        ))
                    }
                }
            }
            _ => out.push(c),
        }
    }
    Ok(out)
}

pub(super) fn only_child(pair: Pair<'_, Rule>) -> Result<Pair<'_, Rule>, ParseError> {
    let span = pair_span(&pair);
    pair.into_inner()
        .next()
        .ok_or_else(|| ParseError::at(span, "syntax node has no value"))
}

pub(super) fn pair_span(pair: &Pair<'_, Rule>) -> Span {
    let span = pair.as_span();
    Span::new(span.start(), span.end())
}

pub(super) fn unexpected(pair: &Pair<'_, Rule>, expected: &str, actual: Rule) -> ParseError {
    ParseError::at(
        pair_span(pair),
        format!("expected {expected}, found {actual:?}"),
    )
}
