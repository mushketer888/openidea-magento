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
    while i > 0 {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            start = Some(i);
            break;
        }
        if matches!(bytes[i], b'>' | b'<' | b'\n') {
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

/// The `Vendor_Module::path/to.phtml`-like run of characters around `offset`:
/// works in attributes, element text and PHP strings alike.
pub fn path_token_at(text: &str, offset: usize) -> &str {
    let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '/' | '-');
    let start = text[..offset].rfind(|c| !part(c)).map_or(0, |i| {
        i + text[i..].chars().next().map_or(1, char::len_utf8)
    });
    let end = text[offset..]
        .find(|c| !part(c))
        .map_or(text.len(), |i| offset + i);
    &text[start..end]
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

/// Methods a class declares only in its docblock: `@method string getLabel()`.
pub fn doc_methods(text: &str) -> Vec<(String, u32)> {
    text.lines()
        .enumerate()
        .filter_map(|(line, raw)| {
            let tag = raw.trim_start().strip_prefix("* @method ")?;
            let before = tag.split_once('(')?.0;
            let name = before.split_whitespace().next_back()?;
            Some((name.to_owned(), line as u32))
        })
        .collect()
}

/// FQNs that the file's class or interface `extends` and `implements`.
pub fn php_parents(text: &str) -> Vec<String> {
    let mut header = String::new();
    for raw in text.lines() {
        // A trailing comment would glue itself to the parent name.
        let line = raw.split("//").next().unwrap_or_default().trim();
        let declares = line
            .split_whitespace()
            .find(|word| !["abstract", "final", "readonly"].contains(word))
            .is_some_and(|word| ["class", "interface", "enum"].contains(&word));
        if !header.is_empty() || declares {
            header.push_str(line);
            header.push(' ');
        }
        if header.contains('{') {
            break;
        }
    }
    let header = header.split('{').next().unwrap_or_default();
    let mut parents = Vec::new();
    let mut listed = false;
    for word in header.split([' ', ',']).filter(|w| !w.is_empty()) {
        match word {
            "extends" | "implements" => listed = true,
            _ if listed => parents.push(php_fqn(text, word)),
            _ => {}
        }
    }
    parents
}

/// `name` as written in `text`, resolved through its `use` lines and namespace.
pub fn php_fqn(text: &str, name: &str) -> String {
    if let Some(absolute) = name.strip_prefix('\\') {
        return absolute.to_owned();
    }
    let mut namespace = "";
    let (head, tail) = name
        .split_once('\\')
        .map_or((name, None), |(h, t)| (h, Some(t)));
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or_default().trim();
        if let Some(rest) = line.strip_prefix("namespace ") {
            namespace = rest.trim_end_matches(';').trim();
        } else if let Some(rest) = line.strip_prefix("use ") {
            // ponytail: grouped `use A\{B, C}` imports are not expanded.
            let rest = rest.trim_end_matches(';');
            let (fqn, alias) = rest.split_once(" as ").unwrap_or((rest, ""));
            let fqn = fqn.trim().trim_start_matches('\\');
            let short = if alias.is_empty() {
                fqn.rsplit('\\').next().unwrap_or(fqn)
            } else {
                alias.trim()
            };
            if short == head {
                return match tail {
                    Some(tail) => format!("{fqn}\\{tail}"),
                    None => fqn.to_owned(),
                };
            }
        }
    }
    if namespace.is_empty() {
        name.to_owned()
    } else {
        format!("{namespace}\\{name}")
    }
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
    fn parents_resolve_through_imports_and_namespace() {
        let php = "<?php\nnamespace A\\B;\nuse X\\Y as Z;\nuse X\\Api\\SaveInterface;\n\nclass C extends Z\n    implements SaveInterface, Local, \\Q\\R\n{\n";
        assert_eq!(
            php_parents(php),
            ["X\\Y", "X\\Api\\SaveInterface", "A\\B\\Local", "Q\\R"]
        );
    }

    #[test]
    fn a_comment_in_the_class_header_is_not_a_parent() {
        let text = "<?php\nnamespace A;\nclass B extends \\C\\D//\\E\\F\n{\n}\n";
        assert_eq!(php_parents(text), ["C\\D"]);
    }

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
