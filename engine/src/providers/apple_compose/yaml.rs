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
fn strip_comment(line: &str) -> &str {
    // The output was always a verbatim prefix of the line, so return a slice
    // instead of collecting every char into a Vec and a fresh String.
    let mut single = false;
    let mut double = false;
    let mut prev: Option<char> = None;
    let mut chars = line.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if double {
            if c == '\\' {
                if let Some((_, next)) = chars.next() {
                    prev = Some(next);
                    continue;
                }
            } else if c == '"' {
                double = false;
            }
            prev = Some(c);
            continue;
        }
        if single {
            if c == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                    prev = Some('\'');
                    continue;
                }
                single = false;
            }
            prev = Some(c);
            continue;
        }
        match c {
            '#' if index == 0 || prev.is_some_and(|p| p.is_whitespace()) => {
                return &line[..index];
            }
            '"' => double = true,
            '\'' => single = true,
            _ => {}
        }
        prev = Some(c);
    }
    line
}

fn lex(input: &str) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    let mut seen_document_start = false;
    for (index, raw) in input.lines().enumerate() {
        let number = index + 1;
        let raw = raw.trim_end_matches('\r');
        let text = strip_comment(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "---" {
            if seen_document_start || !lines.is_empty() {
                bail!("line {number}: multi-document YAML is not supported");
            }
            seen_document_start = true;
            continue;
        }
        if trimmed == "..." {
            bail!("line {number}: multi-document YAML is not supported");
        }
        // Leading indent is ASCII spaces/tabs, so byte count == char count
        // and is a valid slice index, with no per-line String needed.
        let indent = text
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        if text[..indent].contains('\t') {
            bail!("line {number}: tabs are not allowed for indentation");
        }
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
fn split_key(content: &str) -> Option<(&str, &str)> {
    let mut single = false;
    let mut double = false;
    let mut chars = content.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if double {
            if c == '\\' {
                chars.next();
                continue;
            }
            if c == '"' {
                double = false;
            }
            continue;
        }
        if single {
            if c == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                    continue;
                }
                single = false;
            }
            continue;
        }
        match c {
            '"' => double = true,
            '\'' => single = true,
            ':' if chars.peek().is_none_or(|&(_, next)| next.is_whitespace()) => {
                let key = content[..index].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((key, content[index + 1..].trim()));
            }
            _ => {}
        }
    }
    None
}

fn parse_quoted<'a>(text: &'a str, number: usize) -> Result<(String, &'a str)> {
    let mut chars = text.char_indices().peekable();
    let _ = chars.next();
    if text.starts_with('\'') {
        let mut escaped = false;
        while let Some((index, c)) = chars.next() {
            if c == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    escaped = true;
                    chars.next();
                    continue;
                }
                let rest = &text[index + 1..];
                if !escaped {
                    return Ok((text[1..index].to_owned(), rest));
                }
                // Collapse each doubled quote in the known inner slice.
                let inner = &text[1..index];
                let mut out = String::with_capacity(inner.len());
                let mut inner_chars = inner.chars().peekable();
                while let Some(c) = inner_chars.next() {
                    out.push(c);
                    if c == '\'' && inner_chars.peek() == Some(&'\'') {
                        inner_chars.next();
                    }
                }
                return Ok((out, rest));
            }
        }
        bail!("line {number}: unterminated single-quoted string");
    }
    // Find the closing quote first; most quoted scalars need no unescaping,
    // so they can reuse the inner slice directly.
    let mut saw_escape = false;
    let mut closing = None;
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => {
                closing = Some(index);
                break;
            }
            '\\' => {
                saw_escape = true;
                // Validate now so an invalid or dangling escape reports the
                // same error, in the same order, as the old single pass
                // even when the closing quote is also missing.
                match chars.next() {
                    Some((_, '\\' | '"' | 'n' | 't' | 'r' | '0')) => {}
                    Some((_, other)) => {
                        bail!("line {number}: unsupported escape \\{other}")
                    }
                    None => bail!("line {number}: unterminated escape"),
                }
            }
            _ => {}
        }
    }
    let Some(index) = closing else {
        bail!("line {number}: unterminated double-quoted string");
    };
    let rest = &text[index + 1..];
    if !saw_escape {
        return Ok((text[1..index].to_owned(), rest));
    }
    let mut out = String::with_capacity(index);
    let mut inner_chars = text[1..index].chars();
    while let Some(c) = inner_chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let escaped = inner_chars
            .next()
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
    }
    Ok((out, rest))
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
        let number = lines[*index].number;
        if is_seq_item(&lines[*index].content) {
            bail!("line {number}: expected a mapping key");
        }
        let Some((key, rest)) = split_key(&lines[*index].content) else {
            bail!("line {number}: expected 'key: value'");
        };
        let key = key.to_owned();
        if entries.iter().any(|(existing, _)| existing == &key) {
            bail!("line {number}: duplicate key {key}");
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
            let value = parse_inline(rest, number)?;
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
        let number = lines[*index].number;
        let rest = lines[*index].content[1..].trim_start();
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
            items.push(parse_inline(rest, number)?);
            continue;
        }
        let mut item_lines = Vec::new();
        if !rest.is_empty() {
            item_lines.push(Line {
                number,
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
            // An invalid escape is reported even when the string is also
            // unterminated, matching the original single-pass errors.
            ("a: \"\\q\n", "unsupported escape"),
            ("a: \"open\\", "unterminated escape"),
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
