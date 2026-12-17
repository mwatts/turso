//! TCK value, entity, path, list, and map stringification and cell normalization.

use turso_core::{Numeric, Value};

use super::{expectation_step, TckCase};

pub(super) fn expected_rows(case: &TckCase) -> Option<(Vec<Vec<String>>, bool)> {
    let step = expectation_step(case)?;
    if step.value == "the result should be empty" {
        return Some((Vec::new(), true));
    }
    let rows = step.table.as_ref()?.rows.get(1..)?;
    let mut normalized = Vec::with_capacity(rows.len());
    for row in rows {
        let mut normalized_row = Vec::with_capacity(row.len());
        for cell in row {
            normalized_row.push(normalize_expected_scalar(cell)?);
        }
        normalized.push(normalized_row);
    }
    Some((normalized, step.value.ends_with("in order:")))
}

fn normalize_expected_scalar(value: &str) -> Option<String> {
    let value = value.trim();
    if value == "null" {
        return Some("<null>".to_owned());
    }
    if let Some(unquoted) = value
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
    {
        return Some(
            unquoted
                .replace("\\'", "'")
                .replace("\\n", "\n")
                .replace("\\\\", "\\"),
        );
    }
    // Entity, path, and map cells pass through as written: comparison is
    // structural (normalize_cell), so the rendered side lines up.
    if value.starts_with('(') || value.starts_with('<') {
        return Some(value.to_owned());
    }
    if value.starts_with('[') {
        return canonicalize_list(value);
    }
    Some(value.to_owned())
}

pub(super) fn canonicalize_list(value: &str) -> Option<String> {
    let mut canonical = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    let mut quoted = false;
    while let Some(character) = characters.next() {
        match character {
            '\'' if quoted => {
                quoted = false;
                canonical.push('"');
            }
            '\'' => {
                quoted = true;
                canonical.push('"');
            }
            '\\' if quoted => {
                let escaped = characters.next()?;
                if escaped == '"' {
                    canonical.push('\\');
                }
                canonical.push(escaped);
            }
            '"' if quoted => canonical.push_str("\\\""),
            character if character.is_whitespace() && !quoted => {}
            character => canonical.push(character),
        }
    }
    (!quoted).then_some(canonical)
}

pub(super) fn stringify_rows(rows: Vec<Vec<Value>>) -> Vec<Vec<String>> {
    stringify_rows_with_types(rows, None)
}

pub(super) fn stringify_rows_with_types(
    rows: Vec<Vec<Value>>,
    types: Option<&[turso_graph_ir::ValueType]>,
) -> Vec<Vec<String>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .map(|(index, value)| {
                    let boolean = types.is_some_and(|types| {
                        types.get(index) == Some(&turso_graph_ir::ValueType::Boolean)
                    });
                    match value {
                        Value::Null => "<null>".to_owned(),
                        Value::Numeric(Numeric::Integer(value)) if boolean => {
                            if value == 0 { "false" } else { "true" }.to_owned()
                        }
                        Value::Numeric(Numeric::Integer(value)) => value.to_string(),
                        Value::Numeric(Numeric::Float(value)) => {
                            let raw = f64::from(value);
                            let value = if raw == 0.0 { 0.0 } else { raw };
                            if value.fract() == 0.0 {
                                format!("{value:.1}")
                            } else {
                                value.to_string()
                            }
                        }
                        Value::Text(value) => value.to_string(),
                        Value::Blob(value) => format!("{value:?}"),
                    }
                })
                .collect()
        })
        .collect()
}

/// Canonicalizes a result cell for comparison: entity, path, map, and list
/// literals parse into a structural form re-emitted with sorted property
/// keys, normalized quoting, and booleans folded onto their stored integer
/// representation. Non-structural cells pass through unchanged.
pub(super) fn normalize_cell(cell: &str) -> String {
    let mut parser = CellParser {
        input: cell.as_bytes(),
        position: 0,
    };
    match parser.parse_value() {
        Some(value) if parser.at_end() => value,
        _ => cell.to_owned(),
    }
}

/// Converts a TCK Cypher-style literal (single-quoted strings, unquoted map
/// keys) into JSON text.
pub(super) fn cypher_literal_to_json(value: &str) -> Option<String> {
    fn convert(parser: &mut CellParser) -> Option<serde_json::Value> {
        parser.skip_spaces();
        match parser.peek()? {
            b'[' => {
                parser.position += 1;
                let mut items = Vec::new();
                loop {
                    parser.skip_spaces();
                    if parser.peek() == Some(b']') {
                        parser.position += 1;
                        break;
                    }
                    items.push(convert(parser)?);
                    parser.skip_spaces();
                    if parser.peek() == Some(b',') {
                        parser.position += 1;
                    }
                }
                Some(serde_json::Value::Array(items))
            }
            b'{' => {
                parser.position += 1;
                let mut map = serde_json::Map::new();
                loop {
                    parser.skip_spaces();
                    if parser.peek() == Some(b'}') {
                        parser.position += 1;
                        break;
                    }
                    let key = parser.parse_scalar()?;
                    parser.skip_spaces();
                    if parser.peek() == Some(b':') {
                        parser.position += 1;
                    }
                    map.insert(key, convert(parser)?);
                    parser.skip_spaces();
                    if parser.peek() == Some(b',') {
                        parser.position += 1;
                    }
                }
                Some(serde_json::Value::Object(map))
            }
            b'\'' => {
                let quoted = parser.parse_string()?;
                let body = quoted.trim_matches('\'').to_owned();
                Some(serde_json::Value::String(body))
            }
            _ => {
                let token = parser.parse_scalar()?;
                match token.as_str() {
                    "null" => Some(serde_json::Value::Null),
                    "true" => Some(serde_json::Value::Bool(true)),
                    "false" => Some(serde_json::Value::Bool(false)),
                    _ => token
                        .parse::<i64>()
                        .map(serde_json::Value::from)
                        .or_else(|_| token.parse::<f64>().map(serde_json::Value::from))
                        .ok(),
                }
            }
        }
    }
    let mut parser = CellParser {
        input: value.as_bytes(),
        position: 0,
    };
    let converted = convert(&mut parser)?;
    parser.at_end().then(|| converted.to_string())
}

struct CellParser<'a> {
    input: &'a [u8],
    position: usize,
}

impl CellParser<'_> {
    fn at_end(&mut self) -> bool {
        self.skip_spaces();
        self.position >= self.input.len()
    }

    fn skip_spaces(&mut self) {
        while self.input.get(self.position) == Some(&b' ') {
            self.position += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_spaces();
        self.input.get(self.position).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn parse_value(&mut self) -> Option<String> {
        match self.peek()? {
            b'(' => self.parse_entity(b'(', b')'),
            b'[' => {
                // Either a relationship literal [:T {..}] or a list [v, ..].
                let checkpoint = self.position;
                if let Some(entity) = self.parse_entity(b'[', b']') {
                    return Some(entity);
                }
                self.position = checkpoint;
                self.parse_list()
            }
            b'<' => self.parse_path(),
            b'{' => self.parse_map(),
            b'\'' | b'"' => self.parse_string(),
            _ => self.parse_scalar(),
        }
    }

    fn parse_entity(&mut self, open: u8, close: u8) -> Option<String> {
        if !self.eat(open) {
            return None;
        }
        let mut labels = Vec::new();
        while self.eat(b':') {
            labels.push(self.parse_identifier()?);
        }
        let properties = if self.peek() == Some(b'{') {
            self.parse_property_map()?
        } else {
            Vec::new()
        };
        if !self.eat(close) {
            return None;
        }
        let mut rendered = String::new();
        rendered.push(open as char);
        for label in labels {
            rendered.push(':');
            rendered.push_str(&label);
        }
        rendered.push_str(&render_sorted_properties(properties, !rendered.is_empty()));
        rendered.push(close as char);
        Some(rendered)
    }

    fn parse_path(&mut self) -> Option<String> {
        if !self.eat(b'<') {
            return None;
        }
        let mut rendered = String::from("<");
        rendered.push_str(&self.parse_entity(b'(', b')')?);
        loop {
            match self.peek() {
                Some(b'>') => {
                    self.position += 1;
                    rendered.push('>');
                    return Some(rendered);
                }
                Some(b'-') => {
                    self.position += 1;
                    let relationship = self.parse_entity(b'[', b']')?;
                    if self.eat(b'-') {
                        if !self.eat(b'>') {
                            return None;
                        }
                        rendered.push_str(&format!("-{relationship}->"));
                    } else {
                        return None;
                    }
                    rendered.push_str(&self.parse_entity(b'(', b')')?);
                }
                Some(b'<') => {
                    self.position += 1;
                    if !self.eat(b'-') {
                        return None;
                    }
                    let relationship = self.parse_entity(b'[', b']')?;
                    if !self.eat(b'-') {
                        return None;
                    }
                    rendered.push_str(&format!("<-{relationship}-"));
                    rendered.push_str(&self.parse_entity(b'(', b')')?);
                }
                _ => return None,
            }
        }
    }

    fn parse_list(&mut self) -> Option<String> {
        if !self.eat(b'[') {
            return None;
        }
        let mut items = Vec::new();
        if self.peek() != Some(b']') {
            loop {
                items.push(self.parse_value()?);
                if !self.eat(b',') {
                    break;
                }
            }
        }
        if !self.eat(b']') {
            return None;
        }
        Some(format!("[{}]", items.join(", ")))
    }

    fn parse_map(&mut self) -> Option<String> {
        let properties = self.parse_property_map()?;
        Some(format!(
            "{{{}}}",
            sorted_property_entries(properties).join(", ")
        ))
    }

    fn parse_property_map(&mut self) -> Option<Vec<(String, String)>> {
        if !self.eat(b'{') {
            return None;
        }
        let mut properties = Vec::new();
        if self.peek() != Some(b'}') {
            loop {
                let key = self.parse_key()?;
                if !self.eat(b':') {
                    return None;
                }
                properties.push((key, self.parse_value()?));
                if !self.eat(b',') {
                    break;
                }
            }
        }
        if !self.eat(b'}') {
            return None;
        }
        Some(properties)
    }

    fn parse_key(&mut self) -> Option<String> {
        match self.peek()? {
            b'"' | b'\'' => {
                let quoted = self.parse_string()?;
                Some(quoted[1..quoted.len() - 1].to_owned())
            }
            _ => self.parse_identifier(),
        }
    }

    fn parse_identifier(&mut self) -> Option<String> {
        self.skip_spaces();
        let start = self.position;
        while self
            .input
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            self.position += 1;
        }
        (self.position > start)
            .then(|| String::from_utf8_lossy(&self.input[start..self.position]).into_owned())
    }

    fn parse_string(&mut self) -> Option<String> {
        let quote = match self.peek()? {
            b'\'' => b'\'',
            b'"' => b'"',
            _ => return None,
        };
        self.position += 1;
        let mut body = String::new();
        while let Some(&byte) = self.input.get(self.position) {
            self.position += 1;
            if byte == quote {
                return Some(format!("'{body}'"));
            }
            if byte == b'\\' {
                let escaped = *self.input.get(self.position)?;
                self.position += 1;
                match escaped {
                    b'n' => body.push('\n'),
                    b't' => body.push('\t'),
                    b'r' => body.push('\r'),
                    b'\\' => body.push('\\'),
                    b'"' => body.push('"'),
                    b'\'' => body.push('\''),
                    other => {
                        body.push('\\');
                        body.push(other as char);
                    }
                }
            } else {
                // Preserve UTF-8 multi-byte characters accurately.
                let start = self.position - 1;
                while self
                    .input
                    .get(self.position)
                    .is_some_and(|&b| (b & 0xC0) == 0x80)
                {
                    self.position += 1;
                }
                body.push_str(&String::from_utf8_lossy(&self.input[start..self.position]));
            }
        }
        None
    }

    fn parse_scalar(&mut self) -> Option<String> {
        self.skip_spaces();
        let start = self.position;
        while self.input.get(self.position).is_some_and(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+' | b'.')
        }) {
            self.position += 1;
        }
        if self.position == start {
            return None;
        }
        let token = String::from_utf8_lossy(&self.input[start..self.position]).into_owned();
        // Booleans fold onto their stored integer representation; floats
        // fold onto one canonical rendering so `1.0`, `1e0`, and SQLite's
        // `%.15g` output compare equal.
        Some(match token.as_str() {
            "true" => "1".to_owned(),
            "false" => "0".to_owned(),
            _ => {
                if token.contains(['.', 'e', 'E'])
                    && !token.contains("..")
                    && token.parse::<i64>().is_err()
                {
                    if let Ok(value) = token.parse::<f64>() {
                        let value = if value == 0.0 { 0.0 } else { value };
                        return Some(format!("{value:?}"));
                    }
                }
                token
            }
        })
    }
}

fn sorted_property_entries(mut properties: Vec<(String, String)>) -> Vec<String> {
    properties.sort_by(|left, right| left.0.cmp(&right.0));
    properties
        .into_iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect()
}

fn render_sorted_properties(properties: Vec<(String, String)>, spaced: bool) -> String {
    if properties.is_empty() {
        return String::new();
    }
    let body = format!("{{{}}}", sorted_property_entries(properties).join(", "));
    if spaced {
        format!(" {body}")
    } else {
        body
    }
}

/// Renders result rows with graph-aware formatting: node and relationship
/// columns print in the TCK's `(:Label {key: value})` / `[:TYPE {..}]`
/// shapes, resolved from the label/type junctions and fixture tables.
pub(super) fn stringify_rows_with_entities(
    rows: Vec<Vec<Value>>,
    types: Option<&[turso_graph_ir::ValueType]>,
    expected: Option<&[Vec<String>]>,
    connection: &std::sync::Arc<turso_core::Connection>,
    nodes_table: &str,
    edges_table: &str,
) -> Vec<Vec<String>> {
    let col_expects_entities = |col: usize| -> bool {
        expected.is_some_and(|exp_rows| {
            exp_rows.iter().any(|r| {
                r.get(col).is_some_and(|cell| {
                    cell.contains("(:")
                        || cell.contains("[:")
                        || cell.contains("({")
                        || cell.contains("( {")
                        || cell.contains("()")
                })
            })
        })
    };
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .map(|(index, value)| {
                    let column_type = types.and_then(|types| types.get(index));
                    let expects_entities = col_expects_entities(index);
                    match (column_type, &value) {
                        (
                            Some(turso_graph_ir::ValueType::Node),
                            Value::Numeric(Numeric::Integer(identity)),
                        ) => render_node(connection, nodes_table, *identity)
                            .unwrap_or_else(|| identity.to_string()),
                        (
                            Some(turso_graph_ir::ValueType::Relationship),
                            Value::Numeric(Numeric::Integer(identity)),
                        ) => render_relationship(connection, edges_table, *identity)
                            .unwrap_or_else(|| identity.to_string()),
                        (Some(turso_graph_ir::ValueType::Path), Value::Text(json)) => {
                            render_path(connection, nodes_table, edges_table, json.as_str())
                                .unwrap_or_else(|| json.to_string())
                        }
                        (_, Value::Numeric(Numeric::Integer(identity))) if expects_entities => {
                            render_node(connection, nodes_table, *identity)
                                .or_else(|| render_relationship(connection, edges_table, *identity))
                                .unwrap_or_else(|| identity.to_string())
                        }
                        (_, Value::Text(json))
                            if json.as_str().starts_with('[')
                                && json.as_str().contains("\"nodes\"")
                                && json.as_str().contains("\"relationships\"") =>
                        {
                            render_path_list(connection, nodes_table, edges_table, json.as_str())
                                .unwrap_or_else(|| {
                                    stringify_value(
                                        value,
                                        column_type == Some(&turso_graph_ir::ValueType::Boolean),
                                    )
                                })
                        }
                        (_, Value::Text(json))
                            if json.as_str().starts_with('{')
                                && json.as_str().contains("\"nodes\"")
                                && json.as_str().contains("\"relationships\"") =>
                        {
                            render_path(connection, nodes_table, edges_table, json.as_str())
                                .unwrap_or_else(|| {
                                    stringify_value(
                                        value,
                                        column_type == Some(&turso_graph_ir::ValueType::Boolean),
                                    )
                                })
                        }
                        (_, Value::Text(json))
                            if expects_entities
                                && (json.as_str().starts_with('[')
                                    || json.as_str().starts_with('{')) =>
                        {
                            render_entity_container(
                                connection,
                                nodes_table,
                                edges_table,
                                json.as_str(),
                            )
                            .unwrap_or_else(|| {
                                stringify_value(
                                    value,
                                    column_type == Some(&turso_graph_ir::ValueType::Boolean),
                                )
                            })
                        }
                        _ => stringify_value(
                            value,
                            column_type == Some(&turso_graph_ir::ValueType::Boolean),
                        ),
                    }
                })
                .collect()
        })
        .collect()
}

fn render_entity_container(
    connection: &std::sync::Arc<turso_core::Connection>,
    nodes_table: &str,
    edges_table: &str,
    raw_json: &str,
) -> Option<String> {
    fn render_val(
        connection: &std::sync::Arc<turso_core::Connection>,
        nodes_table: &str,
        edges_table: &str,
        val: &serde_json::Value,
    ) -> String {
        match val {
            serde_json::Value::Number(n) => {
                if let Some(id) = n.as_i64() {
                    if let Some(rendered) = render_node(connection, nodes_table, id)
                        .or_else(|| render_relationship(connection, edges_table, id))
                    {
                        return rendered;
                    }
                }
                render_json_property_value(val)
            }
            serde_json::Value::Array(items) => {
                let parts = items
                    .iter()
                    .map(|item| render_val(connection, nodes_table, edges_table, item))
                    .collect::<Vec<_>>();
                format!("[{}]", parts.join(", "))
            }
            serde_json::Value::Object(map) => {
                if map.contains_key("nodes") && map.contains_key("relationships") {
                    if let Some(path) =
                        render_path(connection, nodes_table, edges_table, &val.to_string())
                    {
                        return path;
                    }
                }
                let mut entries = map.iter().collect::<Vec<_>>();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                let parts = entries
                    .into_iter()
                    .map(|(k, v)| {
                        format!(
                            "{k}: {}",
                            render_val(connection, nodes_table, edges_table, v)
                        )
                    })
                    .collect::<Vec<_>>();
                format!("{{{}}}", parts.join(", "))
            }
            other => render_json_property_value(other),
        }
    }
    let parsed: serde_json::Value = serde_json::from_str(raw_json).ok()?;
    Some(render_val(connection, nodes_table, edges_table, &parsed))
}

fn stringify_value(value: Value, boolean: bool) -> String {
    match value {
        Value::Null => "<null>".to_owned(),
        Value::Numeric(Numeric::Integer(value)) if boolean => {
            if value == 0 { "false" } else { "true" }.to_owned()
        }
        Value::Numeric(Numeric::Integer(value)) => value.to_string(),
        Value::Numeric(Numeric::Float(value)) => {
            let raw = f64::from(value);
            let value = if raw == 0.0 { 0.0 } else { raw };
            if value.fract() == 0.0 {
                format!("{value:.1}")
            } else {
                value.to_string()
            }
        }
        Value::Text(value) => value.to_string(),
        Value::Blob(value) => format!("{value:?}"),
    }
}

fn scalar_rows(
    connection: &std::sync::Arc<turso_core::Connection>,
    sql: &str,
) -> Option<Vec<Vec<Value>>> {
    connection
        .prepare_internal(sql)
        .and_then(|mut statement| statement.run_collect_rows())
        .ok()
}

fn render_json_property_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 {
                    format!("{f:.1}")
                } else {
                    f.to_string()
                }
            } else {
                n.to_string()
            }
        }
        serde_json::Value::String(s) => format!("'{}'", s.replace('\'', "\\'")),
        serde_json::Value::Array(items) => {
            let rendered = items
                .iter()
                .map(render_json_property_value)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{rendered}]")
        }
        serde_json::Value::Object(map) => {
            let mut entries = map.iter().collect::<Vec<_>>();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let rendered = entries
                .into_iter()
                .map(|(k, v)| format!("{k}: {}", render_json_property_value(v)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{rendered}}}")
        }
    }
}

fn parse_props_json(raw: &str) -> Vec<(String, String)> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let mut entries = map
        .into_iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k, render_json_property_value(&v)))
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn render_entity(labels: Vec<String>, properties: Vec<(String, String)>, node: bool) -> String {
    let mut inner = String::new();
    for label in labels {
        inner.push(':');
        inner.push_str(&label);
    }
    if !properties.is_empty() {
        if !inner.is_empty() {
            inner.push(' ');
        }
        inner.push('{');
        inner.push_str(
            &properties
                .into_iter()
                .map(|(key, value)| format!("{key}: {value}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        inner.push('}');
    }
    if node {
        format!("({inner})")
    } else {
        format!("[{inner}]")
    }
}

fn render_node(
    connection: &std::sync::Arc<turso_core::Connection>,
    nodes_tbl: &str,
    identity: i64,
) -> Option<String> {
    let rows = scalar_rows(
        connection,
        &format!("SELECT json(labels), json(props) FROM \"{nodes_tbl}\" WHERE id = {identity}"),
    )?;
    let row = rows.first()?;
    let labels = match row.first() {
        Some(Value::Text(raw)) => {
            serde_json::from_str::<Vec<String>>(raw.as_str()).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let properties = match row.get(1) {
        Some(Value::Text(raw)) => parse_props_json(raw.as_str()),
        _ => Vec::new(),
    };
    Some(render_entity(labels, properties, true))
}

fn render_relationship(
    connection: &std::sync::Arc<turso_core::Connection>,
    edges_table: &str,
    identity: i64,
) -> Option<String> {
    let rows = scalar_rows(
        connection,
        &format!("SELECT type, json(props) FROM \"{edges_table}\" WHERE id = {identity}"),
    )?;
    let row = rows.first()?;
    let types = match row.first() {
        Some(Value::Text(t)) => vec![t.to_string()],
        _ => Vec::new(),
    };
    let properties = match row.get(1) {
        Some(Value::Text(raw)) => parse_props_json(raw.as_str()),
        _ => Vec::new(),
    };
    Some(render_entity(types, properties, false))
}

/// Renders a {nodes, relationships} path value in the TCK's
/// `<(a)-[:T]->(b)>` shape, recovering hop directions from the
/// relationship endpoints.
fn render_path(
    connection: &std::sync::Arc<turso_core::Connection>,
    nodes_table: &str,
    edges_table: &str,
    json: &str,
) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(json).ok()?;
    let identities = |key: &str| -> Option<Vec<i64>> {
        parsed
            .get(key)?
            .as_array()?
            .iter()
            .map(serde_json::Value::as_i64)
            .collect()
    };
    let nodes = identities("nodes")?;
    let relationships = identities("relationships")?;
    let mut rendered = String::from("<");
    rendered.push_str(&render_node(connection, nodes_table, *nodes.first()?)?);
    for (index, relationship) in relationships.iter().enumerate() {
        let source = scalar_rows(
            connection,
            &format!("SELECT src FROM \"{edges_table}\" WHERE id = {relationship}"),
        )?
        .into_iter()
        .next()
        .and_then(|row| match row.into_iter().next() {
            Some(Value::Numeric(Numeric::Integer(source))) => Some(source),
            _ => None,
        })?;
        let outgoing = source == nodes[index];
        let arrow = render_relationship(connection, edges_table, *relationship)?;
        if outgoing {
            rendered.push_str(&format!("-{arrow}->"));
        } else {
            rendered.push_str(&format!("<-{arrow}-"));
        }
        rendered.push_str(&render_node(
            connection,
            nodes_table,
            *nodes.get(index + 1)?,
        )?);
    }
    rendered.push('>');
    Some(rendered)
}

fn render_path_list(
    connection: &std::sync::Arc<turso_core::Connection>,
    nodes_table: &str,
    edges_table: &str,
    raw_json: &str,
) -> Option<String> {
    let items: Vec<serde_json::Value> = serde_json::from_str(raw_json).ok()?;
    let mut rendered = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        if !obj.contains_key("nodes") || !obj.contains_key("relationships") {
            return None;
        }
        rendered.push(render_path(
            connection,
            nodes_table,
            edges_table,
            &item.to_string(),
        )?);
    }
    Some(format!("[{}]", rendered.join(", ")))
}
