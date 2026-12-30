//! A strict, dependency-free subset of YAML for Compose files.
//!
//! Supported: block mappings, block sequences, plain scalars, single- and
//! double-quoted scalars, comments, and one-line flow sequences of scalars
//! (`depends_on: [db]`). Everything else - anchors, aliases, tags, flow
//! mappings, block scalars, multi-document streams and tab indentation - is
//! rejected with the line that caused it. A Compose file is untrusted input,
//! so an unsupported construct must never be guessed at.

use anyhow::{bail, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Null,
    Scalar(String),
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl Node {
    pub fn kind(&self) -> &'static str {
        match self {
            Node::Null => "null",
            Node::Scalar(_) => "a scalar",
            Node::Seq(_) => "a sequence",
            Node::Map(_) => "a mapping",
        }
    }
}

#[derive(Debug, Clone)]
struct Line {
    number: usize,
    indent: usize,
    content: String,
}

/// Remove a trailing comment while respecting quotes. `#` only starts a
/// comment at the start of the line or after whitespace, so a URL fragment or
/// an image tag survives untouched.
fn strip_comment(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut single = false;
    let mut double = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if double {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.get(i + 1) {
                    out.push(*next);
                    i += 2;
                    continue;
                }
            } else if c == '"' {
                double = false;
            }
            i += 1;
            continue;
        }
        if single {
            out.push(c);
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                single = false;
            }
            i += 1;
            continue;
        }
        match c {
            '#' if i == 0 || chars[i - 1].is_whitespace() => break,
            '"' => {
                double = true;
                out.push(c);
            }
            '\'' => {
                single = true;
                out.push(c);
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

fn lex(input: &str) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    let mut seen_document_start = false;
    for (index, raw) in input.lines().enumerate() {
        let number = index + 1;
        let raw = raw.trim_end_matches('\r');
        let text = strip_comment(raw);
        if text.trim().is_empty() {
            continue;
        }
        if text.trim() == "---" {
            if seen_document_start || !lines.is_empty() {
                bail!("line {number}: multi-document YAML is not supported");
            }
            seen_document_start = true;
            continue;
        }
        if text.trim() == "..." {
            bail!("line {number}: multi-document YAML is not supported");
        }
        let indent_text: String = text
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        if indent_text.contains('\t') {
            bail!("line {number}: tabs are not allowed for indentation");
        }
        let indent = indent_text.len();
        let content = text[indent..].trim_end().to_owned();
        if content.is_empty() {
            continue;
        }
        lines.push(Line {
            number,
            indent,
            content,
        });
    }
    Ok(lines)
}

fn is_seq_item(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

/// Split `key: value` at the first colon outside quotes that is followed by
/// whitespace or the end of the line. Returns `None` when the text is not a
/// mapping entry (for example `8080:80` inside a sequence item).
fn split_key(content: &str) -> Option<(String, String)> {
    let chars: Vec<char> = content.chars().collect();
    let mut single = false;
    let mut double = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if double {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == '"' {
                double = false;
            }
        } else if single {
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                single = false;
            }
        } else {
            match c {
                '"' => double = true,
                '\'' => single = true,
                ':' if chars
                    .get(i + 1)
                    .map(|next| next.is_whitespace())
                    .unwrap_or(true) =>
                {
                    let key: String = chars[..i].iter().collect();
                    let value: String = chars[i + 1..].iter().collect();
                    let key = key.trim().to_owned();
                    if key.is_empty() {
                        return None;
                    }
                    return Some((key, value.trim().to_owned()));
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn parse_quoted(text: &str, number: usize) -> Result<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.first() == Some(&'\'') {
        let mut out = String::new();
        let mut i = 1;
        while i < chars.len() {
            if chars[i] == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                let rest: String = chars[i + 1..].iter().collect();
                return Ok((out, rest));
            }
            out.push(chars[i]);
            i += 1;
        }
        bail!("line {number}: unterminated single-quoted string");
    }
    let mut out = String::new();
    let mut i = 1;
    while i < chars.len() {
        match chars[i] {
            '"' => {
                let rest: String = chars[i + 1..].iter().collect();
                return Ok((out, rest));
            }
            '\\' => {
                let escaped = chars
                    .get(i + 1)
                    .copied()
                    .ok_or_else(|| anyhow::anyhow!("line {number}: unterminated escape"))?;
                match escaped {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    other => bail!("line {number}: unsupported escape \\{other}"),
                }
                i += 2;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    bail!("line {number}: unterminated double-quoted string")
}

/// Split a flow sequence body on commas outside quotes. Nested collections
/// are rejected by the caller.
fn split_flow(body: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut single = false;
    let mut double = false;
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if double {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == '"' {
                double = false;
            }
        } else if single {
            if c == '\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                single = false;
            }
        } else {
            match c {
                '"' => double = true,
                '\'' => single = true,
                ',' => {
                    parts.push(&body[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    parts.push(&body[start..]);
    parts
}

fn parse_inline(value: &str, number: usize) -> Result<Node> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(Node::Null);
    }
    let first = value.chars().next().unwrap_or_default();
    if first == '\'' || first == '"' {
        let (text, rest) = parse_quoted(value, number)?;
        if !rest.trim().is_empty() {
            bail!("line {number}: unexpected text after a quoted string");
        }
        return Ok(Node::Scalar(text));
    }
    if first == '[' {
        if !value.ends_with(']') {
            bail!("line {number}: unterminated flow sequence");
        }
        let body = &value[1..value.len() - 1];
        if body.trim().is_empty() {
            return Ok(Node::Seq(Vec::new()));
        }
        let mut items = Vec::new();
        for part in split_flow(body) {
            let part = part.trim();
            if part.is_empty() {
                bail!("line {number}: empty item in flow sequence");
            }
            if part.contains(['[', ']', '{', '}']) {
                bail!("line {number}: nested flow collections are not supported");
            }
            items.push(parse_inline(part, number)?);
        }
        return Ok(Node::Seq(items));
    }
    if first == '{' {
        if value == "{}" {
            return Ok(Node::Map(Vec::new()));
        }
        bail!("line {number}: flow mappings are not supported; use block mappings");
    }
    match first {
        '&' => bail!("line {number}: YAML anchors are not supported"),
        '*' => bail!("line {number}: YAML aliases are not supported"),
        '!' => bail!("line {number}: YAML tags are not supported"),
        '|' | '>' => bail!("line {number}: block scalars are not supported"),
        _ => {}
    }
    Ok(Node::Scalar(value.to_owned()))
}

fn parse_block(lines: &[Line], index: &mut usize, indent: usize) -> Result<Node> {
    if *index >= lines.len() {
        return Ok(Node::Null);
    }
    if is_seq_item(&lines[*index].content) {
        parse_seq(lines, index, indent)
    } else {
        parse_map(lines, index, indent)
    }
}

fn parse_map(lines: &[Line], index: &mut usize, indent: usize) -> Result<Node> {
    let mut entries: Vec<(String, Node)> = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent {
        let line = lines[*index].clone();
        if is_seq_item(&line.content) {
            bail!("line {}: expected a mapping key", line.number);
        }
        let Some((key, rest)) = split_key(&line.content) else {
            bail!("line {}: expected 'key: value'", line.number);
        };
        if entries.iter().any(|(existing, _)| existing == &key) {
            bail!("line {}: duplicate key {key}", line.number);
        }
        *index += 1;
        let value = if rest.is_empty() {
            if *index < lines.len() && lines[*index].indent > indent {
                let child = lines[*index].indent;
                parse_block(lines, index, child)?
            } else {
                Node::Null
            }
        } else {
            let value = parse_inline(&rest, line.number)?;
            if *index < lines.len() && lines[*index].indent > indent {
                bail!(
                    "line {}: unexpected indentation after a value",
                    lines[*index].number
                );
            }
            value
        };
        entries.push((key, value));
    }
    if *index < lines.len() && lines[*index].indent > indent {
        bail!("line {}: unexpected indentation", lines[*index].number);
    }
    Ok(Node::Map(entries))
}

fn parse_seq(lines: &[Line], index: &mut usize, indent: usize) -> Result<Node> {
    let mut items = Vec::new();
    while *index < lines.len()
        && lines[*index].indent == indent
        && is_seq_item(&lines[*index].content)
    {
        let line = lines[*index].clone();
        let rest = line.content[1..].trim_start();
        let item_indent = indent + 2;
        *index += 1;
        // A plain item is a scalar or flow sequence, not the start of a block.
        // Only `- key: value` and `- - nested` open a nested block.
        if !rest.is_empty() && !is_seq_item(rest) && split_key(rest).is_none() {
            if *index < lines.len() && lines[*index].indent > indent {
                bail!(
                    "line {}: unexpected indentation after a sequence item",
                    lines[*index].number
                );
            }
            items.push(parse_inline(rest, line.number)?);
            continue;
        }
        let mut item_lines = Vec::new();
        if !rest.is_empty() {
            item_lines.push(Line {
                number: line.number,
                indent: item_indent,
                content: rest.to_owned(),
            });
        }
        while *index < lines.len() && lines[*index].indent > indent {
            item_lines.push(lines[*index].clone());
            *index += 1;
        }
        if item_lines.is_empty() {
            items.push(Node::Null);
        } else {
            let mut inner = 0;
            let first = item_lines[0].indent;
            let node = parse_block(&item_lines, &mut inner, first)?;
            if inner < item_lines.len() {
                bail!("line {}: unexpected indentation", item_lines[inner].number);
            }
            items.push(node);
        }
    }
    if *index < lines.len() && lines[*index].indent == indent {
        bail!(
            "line {}: cannot mix sequence and mapping entries at one level",
            lines[*index].number
        );
    }
    Ok(Node::Seq(items))
}

pub fn parse(input: &str) -> Result<Node> {
    let lines = lex(input)?;
    if lines.is_empty() {
        return Ok(Node::Null);
    }
    let mut index = 0;
    let node = parse_block(&lines, &mut index, lines[0].indent)?;
    if index < lines.len() {
        bail!("line {}: unexpected content", lines[index].number);
    }
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(node: &Node) -> &[(String, Node)] {
        match node {
            Node::Map(entries) => entries,
            other => panic!("expected a mapping, got {other:?}"),
        }
    }

    fn field<'a>(node: &'a Node, key: &str) -> &'a Node {
        map(node)
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
            .unwrap_or_else(|| panic!("missing key {key}"))
    }

    #[test]
    fn parses_nested_mappings_and_sequences() {
        let input = "\
services:
  web:
    image: nginx:1.25
    command: [\"sh\", \"-c\", \"echo hi\"]
    depends_on: [db]
    ports:
      - \"8080:80\"
      - 127.0.0.1:8443:443
  db:
    image: postgres
";
        let root = parse(input).unwrap();
        let services = field(&root, "services");
        assert_eq!(map(services).len(), 2);
        let web = field(services, "web");
        assert_eq!(field(web, "image"), &Node::Scalar("nginx:1.25".into()));
        let command = field(web, "command");
        assert_eq!(
            command,
            &Node::Seq(vec![
                Node::Scalar("sh".into()),
                Node::Scalar("-c".into()),
                Node::Scalar("echo hi".into()),
            ])
        );
        assert_eq!(
            field(web, "depends_on"),
            &Node::Seq(vec![Node::Scalar("db".into())])
        );
        let ports = field(web, "ports");
        match ports {
            Node::Seq(items) => {
                assert_eq!(items[0], Node::Scalar("8080:80".into()));
                assert_eq!(items[1], Node::Scalar("127.0.0.1:8443:443".into()));
            }
            other => panic!("expected a sequence, got {other:?}"),
        }
    }

    #[test]
    fn handles_quotes_and_comments() {
        let input = "\
# leading comment
image: \"nginx # not a comment\" # trailing
single: 'it''s here'
empty: \"\"
hash: http://example.test/#frag
plain: value # comment
";
        let root = parse(input).unwrap();
        assert_eq!(
            field(&root, "image"),
            &Node::Scalar("nginx # not a comment".into())
        );
        assert_eq!(field(&root, "single"), &Node::Scalar("it's here".into()));
        assert_eq!(field(&root, "empty"), &Node::Scalar(String::new()));
        assert_eq!(
            field(&root, "hash"),
            &Node::Scalar("http://example.test/#frag".into())
        );
        assert_eq!(field(&root, "plain"), &Node::Scalar("value".into()));
    }

    #[test]
    fn sequence_items_can_be_mappings() {
        let input = "\
services:
  - name: web
    image: nginx
  - name: db
";
        let root = parse(input).unwrap();
        let services = field(&root, "services");
        match services {
            Node::Seq(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(field(&items[0], "name"), &Node::Scalar("web".into()));
                assert_eq!(field(&items[0], "image"), &Node::Scalar("nginx".into()));
                assert_eq!(field(&items[1], "name"), &Node::Scalar("db".into()));
            }
            other => panic!("expected a sequence, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unsupported_syntax_with_a_line() {
        for (input, needle) in [
            ("a: &anchor x\n", "anchors"),
            ("a: *alias\n", "aliases"),
            ("a: !!str x\n", "tags"),
            ("a: {b: c}\n", "flow mappings"),
            ("a: |\n  text\n", "block scalars"),
            ("a:\n\tb: c\n", "tabs"),
            ("a: 1\na: 2\n", "duplicate key"),
            ("a:\n  b: 1\n c: 2\n", "unexpected indentation"),
            ("a: [1, [2]]\n", "nested flow"),
            ("a: 'unterminated\n", "unterminated"),
            ("---\na: 1\n---\nb: 2\n", "multi-document"),
        ] {
            let error = parse(input).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(needle), "{input:?} => {message}");
            assert!(message.contains("line"), "{input:?} => {message}");
        }
    }

    #[test]
    fn rejects_mixed_collections() {
        let error = parse("a:\n  - one\n  key: value\n").unwrap_err();
        assert!(format!("{error:#}").contains("cannot mix"));
    }

    #[test]
    fn empty_input_is_null() {
        assert_eq!(parse("").unwrap(), Node::Null);
        assert_eq!(parse("# only a comment\n").unwrap(), Node::Null);
    }

    #[test]
    fn handles_crlf_escapes_null_values_and_flow_edges() {
        // CRLF input parses identically to LF.
        let root = parse("a: 1\r\nb: two\r\n").unwrap();
        assert_eq!(field(&root, "a"), &Node::Scalar("1".into()));
        assert_eq!(field(&root, "b"), &Node::Scalar("two".into()));

        let root = parse(
            "empty:\nnext: 1\nquoted: \"line\\n\\t\\\"\\\\\"\nflow: [\"a,b\", 'c''d', plain]\nempty_flow: []\nempty_map: {}\nnested:\n  - - one\n    - two\n",
        )
        .unwrap();
        assert_eq!(field(&root, "empty"), &Node::Null);
        assert_eq!(field(&root, "next"), &Node::Scalar("1".into()));
        assert_eq!(field(&root, "quoted"), &Node::Scalar("line\n\t\"\\".into()));
        assert_eq!(
            field(&root, "flow"),
            &Node::Seq(vec![
                Node::Scalar("a,b".into()),
                Node::Scalar("c'd".into()),
                Node::Scalar("plain".into()),
            ])
        );
        assert_eq!(field(&root, "empty_flow"), &Node::Seq(Vec::new()));
        assert_eq!(field(&root, "empty_map"), &Node::Map(Vec::new()));
        assert_eq!(
            field(&root, "nested"),
            &Node::Seq(vec![Node::Seq(vec![
                Node::Scalar("one".into()),
                Node::Scalar("two".into()),
            ])])
        );

        for (input, needle) in [
            ("a: \"line\\n\" trailing\n", "unexpected text"),
            ("a: \"\\q\"\n", "unsupported escape"),
            ("a: \"open\\", "unterminated"),
            ("a: [b,]\n", "empty item"),
            ("a: [b] trailing\n", "unterminated flow"),
            ("a: {b: c}\n", "flow mappings"),
        ] {
            let error = parse(input).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(needle), "{input:?} => {message}");
        }
    }
}
