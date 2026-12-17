//! Named Cypher query parameters (`$name`) and EXPLAIN prefix helper.

use std::collections::HashMap;

use turso_core::Value;

/// Named parameter bindings passed to parameterized Cypher queries (`$name`).
#[derive(Debug, Clone, Default)]
pub struct Parameters {
    values: HashMap<String, Value>,
}

impl Parameters {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces parameter `name` (with or without leading `$`).
    pub fn insert(&mut self, name: impl Into<String>, value: Value) -> Option<Value> {
        let key = normalize_param_name(&name.into());
        self.values.insert(key, value)
    }

    /// Builder-style helper for chaining parameter bindings.
    pub fn with(mut self, name: impl Into<String>, value: Value) -> Self {
        self.insert(name, value);
        self
    }

    /// Looks up parameter `name` (with or without leading `$`).
    pub fn get(&self, name: &str) -> Option<&Value> {
        let key = name.strip_prefix('$').unwrap_or(name);
        self.values.get(key)
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v))
    }
}

impl From<HashMap<String, Value>> for Parameters {
    fn from(map: HashMap<String, Value>) -> Self {
        let mut params = Self::new();
        for (k, v) in map {
            params.insert(k, v);
        }
        params
    }
}

impl<K: Into<String>> FromIterator<(K, Value)> for Parameters {
    fn from_iter<T: IntoIterator<Item = (K, Value)>>(iter: T) -> Self {
        let mut params = Self::new();
        for (k, v) in iter {
            params.insert(k, v);
        }
        params
    }
}

/// Strips a leading `EXPLAIN`, `EXPLAIN (options)`, `EXPLAIN QUERY PLAN`, or
/// `PROFILE` prefix from a Cypher query string. Returns `(is_explain, inner)`.
pub fn strip_explain_prefix(input: &str) -> (bool, &str) {
    let trimmed = input.trim_start();
    if let Some(rest) = strip_keyword_ci(trimmed, "EXPLAIN") {
        let mut rest = rest.trim_start();
        if let Some(after_paren) = rest.strip_prefix('(') {
            if let Some(close) = after_paren.find(')') {
                rest = after_paren[close + 1..].trim_start();
            }
        }
        if let Some(after_query) = strip_keyword_ci(rest, "QUERY") {
            let after_query = after_query.trim_start();
            if let Some(after_plan) = strip_keyword_ci(after_query, "PLAN") {
                return (true, after_plan.trim_start());
            }
        }
        return (true, rest);
    }
    if let Some(rest) = strip_keyword_ci(trimmed, "PROFILE") {
        return (true, rest.trim_start());
    }
    (false, trimmed)
}

fn normalize_param_name(name: &str) -> String {
    name.strip_prefix('$').unwrap_or(name).to_owned()
}

fn strip_keyword_ci<'a>(input: &'a str, kw: &str) -> Option<&'a str> {
    let prefix = input.get(..kw.len())?;
    if !prefix.eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &input[kw.len()..];
    match rest.chars().next() {
        Some(ch) if ch.is_whitespace() => Some(rest),
        _ => None,
    }
}
