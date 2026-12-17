//! Pattern walkers (paths, nodes, relationships, ranges, and n-ary role patterns).

use pest::iterators::Pair;

use crate::{
    Direction, NodePattern, PathPattern, Pattern, PatternElement, RelationshipPattern,
    RelationshipRange, RoleArgument, RolePattern, ShortestPathKind, Span, Spanned,
};

use super::expr::{walk_expression, walk_map};
use super::{
    only_child, pair_span, unexpected, walk_identifier, ParseError, ParsedProperties, Rule,
};

pub(super) fn walk_path(pair: Pair<'_, Rule>) -> Result<PathPattern, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner().peekable();
    let variable = if inner
        .peek()
        .is_some_and(|pair| pair.as_rule() == Rule::identifier)
    {
        Some(walk_identifier(inner.next().expect("peeked identifier")))
    } else {
        None
    };
    let first_pair = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "path has no start node"))?;
    if first_pair.as_rule() == Rule::shortest_path_pattern {
        let mut sp = first_pair.into_inner();
        let kw = sp
            .next()
            .ok_or_else(|| ParseError::at(span, "shortest path missing keyword"))?;
        let kind = if kw.as_str().eq_ignore_ascii_case("allshortestpaths") {
            ShortestPathKind::All
        } else {
            ShortestPathKind::Single
        };
        let start_node = walk_node(
            sp.next()
                .ok_or_else(|| ParseError::at(span, "shortest path missing start node"))?,
        )?;
        let rel = walk_relationship(
            sp.next()
                .ok_or_else(|| ParseError::at(span, "shortest path missing relationship"))?,
        )?;
        let end_node = walk_node(
            sp.next()
                .ok_or_else(|| ParseError::at(span, "shortest path missing end node"))?,
        )?;
        return Ok(PathPattern {
            variable,
            shortest_path: Some(kind),
            start: start_node,
            steps: vec![(rel, end_node)],
            span,
        });
    }
    let start = walk_node(first_pair)?;
    let mut steps = Vec::new();
    while let Some(relationship) = inner.next() {
        let relationship = walk_relationship(relationship)?;
        let node = inner
            .next()
            .ok_or_else(|| ParseError::at(span, "relationship has no target node"))?;
        steps.push((relationship, walk_node(node)?));
    }
    Ok(PathPattern {
        variable,
        shortest_path: None,
        start,
        steps,
        span,
    })
}

pub(super) fn walk_node(pair: Pair<'_, Rule>) -> Result<NodePattern, ParseError> {
    let span = pair_span(&pair);
    let mut variable = None;
    let mut labels = Vec::new();
    let mut properties = Vec::new();
    let mut has_property_map = false;
    for child in pair.into_inner() {
        match child.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(child)),
            Rule::node_labels => {
                labels.extend(child.into_inner().map(walk_identifier));
            }
            Rule::map_literal => {
                has_property_map = true;
                properties = walk_map(child)?;
            }
            rule => return Err(unexpected(&child, "node component", rule)),
        }
    }
    Ok(NodePattern {
        variable,
        labels,
        properties,
        has_property_map,
        span,
    })
}

pub(super) fn walk_relationship(pair: Pair<'_, Rule>) -> Result<RelationshipPattern, ParseError> {
    let span = pair_span(&pair);
    let child = only_child(pair)?;
    let direction = match child.as_rule() {
        Rule::bidirectional_relationship | Rule::undirected_relationship => Direction::Both,
        Rule::incoming_relationship => Direction::Incoming,
        Rule::outgoing_relationship => Direction::Outgoing,
        rule => return Err(unexpected(&child, "relationship", rule)),
    };
    let mut variable = None;
    let mut types = Vec::new();
    let mut range = None;
    let mut properties = Vec::new();
    for body in child.into_inner() {
        if body.as_rule() != Rule::relationship_body {
            continue;
        }
        (variable, types, range, properties) = walk_relationship_body(body)?;
    }
    Ok(RelationshipPattern {
        variable,
        types,
        direction,
        range,
        properties,
        span,
    })
}

/// Shared by `walk_relationship` (which wraps this in a direction) and
/// `walk_role_pattern` (which has no direction to wrap it in).
type RelationshipBodyParts = (
    Option<Spanned<String>>,
    Vec<Spanned<String>>,
    Option<Spanned<RelationshipRange>>,
    ParsedProperties,
);

fn walk_relationship_body(body: Pair<'_, Rule>) -> Result<RelationshipBodyParts, ParseError> {
    let mut variable = None;
    let mut types = Vec::new();
    let mut range = None;
    let mut properties = Vec::new();
    for item in body.into_inner() {
        match item.as_rule() {
            Rule::identifier => variable = Some(walk_identifier(item)),
            Rule::relationship_types => {
                types.extend(item.into_inner().map(walk_identifier));
            }
            Rule::range_literal => {
                let item_span = pair_span(&item);
                range = Some(Spanned::new(
                    parse_range(item.as_str(), item_span)?,
                    item_span,
                ));
            }
            Rule::map_literal => properties = walk_map(item)?,
            rule => return Err(unexpected(&item, "relationship component", rule)),
        }
    }
    Ok((variable, types, range, properties))
}

pub(super) fn walk_pattern(pair: Pair<'_, Rule>) -> Result<Pattern, ParseError> {
    let span = pair_span(&pair);
    let elements = pair
        .into_inner()
        .filter(|item| item.as_rule() == Rule::pattern_element)
        .map(|element| {
            let inner = only_child(element)?;
            Ok(match inner.as_rule() {
                Rule::role_pattern => PatternElement::Roles(walk_role_pattern(inner)?),
                Rule::path_pattern => PatternElement::Path(walk_path(inner)?),
                rule => return Err(unexpected(&inner, "pattern element", rule)),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Pattern { elements, span })
}

pub(super) fn walk_role_pattern(pair: Pair<'_, Rule>) -> Result<RolePattern, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let body = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role pattern has no relationship body"))?;
    let (variable, types, range, properties) = walk_relationship_body(body)?;
    if let Some(range) = range {
        // A hop range names a repetition of one relationship. It has no
        // meaning on a role list, and accepting it silently would let
        // `[r:T*1..3](start: a)` look supported.
        return Err(ParseError::at(
            range.span,
            "a hop range has no meaning on a role pattern",
        ));
    }
    let arguments = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role pattern has no role arguments"))?;
    let roles = arguments
        .into_inner()
        .map(walk_role_argument)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RolePattern {
        variable,
        types,
        properties,
        roles,
        span,
    })
}

pub(super) fn walk_role_argument(pair: Pair<'_, Rule>) -> Result<RoleArgument, ParseError> {
    let span = pair_span(&pair);
    let mut inner = pair.into_inner();
    let name = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role argument has no name"))?;
    let player = inner
        .next()
        .ok_or_else(|| ParseError::at(span, "role argument has no player"))?;
    Ok(RoleArgument {
        name: walk_identifier(name),
        player: walk_expression(player)?,
        span,
    })
}

fn parse_range(text: &str, span: Span) -> Result<RelationshipRange, ParseError> {
    let body = text
        .strip_prefix('*')
        .ok_or_else(|| ParseError::at(span, "invalid range"))?;
    if let Some((minimum, maximum)) = body.split_once("..") {
        return Ok(RelationshipRange {
            min: parse_optional_u32(minimum, span)?,
            max: parse_optional_u32(maximum, span)?,
        });
    }
    if body.is_empty() {
        return Ok(RelationshipRange {
            min: None,
            max: None,
        });
    }
    let exact = parse_u32(body, span)?;
    Ok(RelationshipRange {
        min: Some(exact),
        max: Some(exact),
    })
}

fn parse_optional_u32(text: &str, span: Span) -> Result<Option<u32>, ParseError> {
    if text.is_empty() {
        Ok(None)
    } else {
        parse_u32(text, span).map(Some)
    }
}

fn parse_u32(text: &str, span: Span) -> Result<u32, ParseError> {
    text.replace('_', "").parse().map_err(|_| {
        ParseError::at(
            span,
            "relationship range is outside the supported u32 range",
        )
    })
}
