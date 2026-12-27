//! Text helpers: offsets → lines, token under caret, PHP method lines.

/// The byte offset at the start of `line` (0-based).
pub fn line_start(text: &str, line: u32) -> usize {
    let mut current = 0u32;
    let mut offset = 0usize;
    for (i, b) in text.bytes().enumerate() {
        if current == line {
            return i;
        }
        if b == b'\n' {
            current += 1;
            offset = i + 1;
        }
    }
    // Past the last line: the end of the document.
    if line > current { text.len() } else { offset }
}

/// Byte offset of a UTF-16 (line, column) position; clamped to the line end.
pub fn offset_of(text: &str, line: u32, column: u32) -> usize {
    let start = line_start(text, line);
    let rest = &text[start..];
    let end = rest.find('\n').map(|i| start + i).unwrap_or(text.len());
    let mut seen = 0u32;
    for (i, ch) in text[start..end].char_indices() {
        if seen >= column {
            return start + i;
        }
        seen += ch.len_utf16() as u32;
    }
    end
}

/// A quoted XML attribute/string value containing `offset`, with its byte span.
pub fn xml_string_at(text: &str, offset: usize) -> Option<(String, usize, usize)> {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut i = offset.min(bytes.len().saturating_sub(1));
    while i > 0 && i + 64 > offset {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            start = Some(i);
            break;
        }
        if bytes[i] == b'>' || bytes[i] == b'<' {
            break;
        }
        i -= 1;
    }
    let start = start?;
    let quote = bytes[start];
    let end = text[start + 1..]
        .find(quote as char)
        .map(|i| start + 1 + i)?;
    if offset <= end {
        Some((text[start + 1..end].to_owned(), start + 1, end))
    } else {
        None
    }
}

/// PHP methods declared in a class body: `(name, 0-based line)`.
pub fn php_methods(text: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    for (line, raw) in text.lines().enumerate() {
        let Some(pos) = raw.find("function") else {
            continue;
        };
        let after = raw[pos + "function".len()..].trim_start();
        let after = after
            .strip_prefix('&')
            .map(str::trim_start)
            .unwrap_or(after);
        let name: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() && after.len() > name.len() && !after[name.len()..].starts_with('(') {
            // `function ()` closures and `function` in strings: skip when not a declaration.
            if !after[name.len()..].trim_start().starts_with('(') {
                continue;
            }
        }
        if name.is_empty() {
            continue;
        }
        out.push((name, line as u32));
    }
    out
}

/// Line of the `class X` (or `interface X`/`trait X`) declaration.
pub fn php_type_line(text: &str, short_name: &str) -> Option<u32> {
    for (line, raw) in text.lines().enumerate() {
        for kw in ["class ", "interface ", "trait ", "enum "] {
            if let Some(pos) = raw.find(kw) {
                let rest = &raw[pos + kw.len()..];
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if name == short_name {
                    return Some(line as u32);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_columns() {
        assert_eq!(line_start("one\ntwo\nthree", 1), 4);
        assert_eq!(offset_of("ab\ncd", 1, 1), 4);
        assert_eq!(
            offset_of("ab\ncd", 9, 0),
            5,
            "past the last line clamps to its end"
        );
    }

    #[test]
    fn php_method_lines() {
        let text = "<?php\nclass A {\n    public function execute() {}\n    public function beforeExecute($x) {}\n}\n";
        let methods = php_methods(text);
        assert!(methods.contains(&("execute".into(), 2)));
        assert!(methods.contains(&("beforeExecute".into(), 3)));
        assert_eq!(php_type_line(text, "A"), Some(1));
    }

    #[test]
    fn xml_token_under_caret() {
        let text = "<preference for=\"A\\B\" type=\"X\\Y\"/>";
        let at = text.find("X\\Y").unwrap() + 1;
        assert_eq!(
            xml_string_at(text, at).map(|t| t.0),
            Some("X\\Y".to_string())
        );
    }
}
