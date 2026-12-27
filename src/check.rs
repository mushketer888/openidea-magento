//! Inspections of the edited document.

use crate::model::{self, ModuleIndex, Usages};
use openidea_plugin::providers::Document;
use openidea_plugin::{Diagnostic, Position, Range, Severity, host};
use quick_xml::events::Event;

/// `cacheable="false"` in any layout turns the full page cache off.
pub fn uncacheable(doc: &Document) -> Vec<Diagnostic> {
    const ATTRIBUTE: &str = "cacheable=\"false\"";
    if !doc.path.contains("/layout/") || !doc.path.ends_with(".xml") {
        return Vec::new();
    }
    doc.text
        .match_indices(ATTRIBUTE)
        .map(|(at, found)| {
            warning(
                &doc.text,
                at,
                found.len(),
                "cacheable=\"false\" disables the full page cache for every page using this layout"
                    .into(),
            )
        })
        .collect()
}

/// `module.xml` and `registration.php` of an app/code module must name it
/// after its directory.
pub fn module_name(doc: &Document) -> Vec<Diagnostic> {
    let Some((_, inside)) = doc.path.split_once("/app/code/") else {
        return Vec::new();
    };
    let parts: Vec<&str> = inside.split('/').collect();
    let declared = match parts[..] {
        [_, _, "etc", "module.xml"] => xml_names(&doc.text)
            .into_iter()
            .find(|n| n.depth == 1 && n.element == "module" && n.attribute == "name")
            .map(|n| (n.at, n.value)),
        [_, _, "registration.php"] => registered(&doc.text),
        _ => None,
    };
    let Some((at, name)) = declared else {
        return Vec::new();
    };
    let expected = format!("{}_{}", parts[0], parts[1]);
    if name == expected {
        return Vec::new();
    }
    let message = format!("Module name should be {expected}, after its directory");
    vec![warning(&doc.text, at, name.len(), message)]
}

/// Classes and virtual types an XML file names that do not exist.
pub fn unknown_classes(
    project: &host::Project,
    index: &ModuleIndex,
    usages: &Usages,
    doc: &Document,
) -> Vec<Diagnostic> {
    let Some(file) = doc.path.rsplit('/').next() else {
        return Vec::new();
    };
    let layout = doc.path.contains("/layout/");
    if !file.ends_with(".xml") || (index.modules.is_empty() && index.psr4.is_empty()) {
        return Vec::new();
    }
    let names = xml_names(&doc.text);
    let declared: Vec<&str> = names
        .iter()
        .filter(|n| n.element == "virtualtype" && n.attribute == "name")
        .map(|n| n.value.as_str())
        .collect();
    names
        .iter()
        .filter(|n| {
            matches!(
                (file, n.element.as_str(), n.attribute),
                ("di.xml", "preference", "for" | "type")
                    | ("di.xml", "type", "name")
                    | ("di.xml", "plugin" | "virtualtype", "type")
                    | ("events.xml", "observer", "instance")
                    | ("webapi.xml", "service", "class")
                    | ("crontab.xml", "job", "instance")
            ) || (layout && n.element == "block" && n.attribute == "class")
                || (file == "di.xml" && n.attribute == "object")
        })
        .filter(|n| {
            let fqn = n.value.trim_start_matches('\\');
            // ponytail: virtual types added elsewhere since the last index
            // reload are reported until the next one.
            !declared.contains(&n.value.as_str())
                && !usages.virtual_types.contains(fqn)
                && !exists(project, index, fqn)
        })
        .map(|n| {
            let message = format!("Class or virtual type {} does not exist", n.value);
            warning(&doc.text, n.at, n.value.len(), message)
        })
        .collect()
}

/// Whether `fqn` may exist: `true` also when there is no way to tell.
fn exists(project: &host::Project, index: &ModuleIndex, fqn: &str) -> bool {
    // Names without a namespace are virtual types or PHP's own classes.
    if !fqn.contains('\\')
        || ["Extension", "ExtensionInterface", "ExtensionFactory", "ExtensionInterfaceFactory"]
            .iter()
            .any(|suffix| fqn.ends_with(suffix))
    {
        return true;
    }
    // Factories and proxies are generated from the class they are named after.
    let generated = ["\\Proxy", "\\Interceptor", "Factory"]
        .iter()
        .find_map(|suffix| fqn.strip_suffix(suffix));
    let mut known = false;
    for name in std::iter::once(fqn).chain(generated) {
        let mut candidates = model::class_candidates(index, name);
        // A module created since the last index reload.
        let parts: Vec<&str> = name.splitn(3, '\\').collect();
        if let [vendor, module, rest] = parts[..] {
            candidates.push(format!(
                "app/code/{vendor}/{module}/{}.php",
                rest.replace('\\', "/")
            ));
        }
        known |= !model::class_candidates(index, name).is_empty();
        if candidates.iter().any(|p| project.exists(p).unwrap_or(true)) {
            return true;
        }
    }
    // No prefix covers it: only report namespaces that are surely scanned.
    let vendor = fqn.split('\\').next().unwrap_or_default();
    let prefix = format!("{vendor}_");
    let ours = index
        .modules
        .iter()
        .any(|m| m.dir.contains("app/code/") && m.name.starts_with(&prefix));
    let magento = vendor == "Magento"
        && index.psr4.iter().any(|p| p.prefix == "Magento\\Framework\\");
    !(known || ours || magento)
}

struct Name {
    element: String,
    /// `object` for the text of an `xsi:type="object"` element.
    attribute: &'static str,
    value: String,
    at: usize,
    depth: usize,
}

/// The attribute values and object arguments of `xml`, outside comments.
fn xml_names(xml: &str) -> Vec<Name> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut found = Vec::new();
    let mut depth = 0;
    let mut object = false;
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event();
        let end = reader.buffer_position() as usize;
        let raw = xml.get(start..end).unwrap_or_default();
        match event {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                let element = String::from_utf8_lossy(e.name().as_ref().as_bytes())
                    .to_ascii_lowercase();
                for attribute in ["name", "for", "type", "class", "instance"] {
                    if let Some((at, value)) = attribute_value(raw, attribute) {
                        found.push(Name {
                            element: element.clone(),
                            attribute,
                            value: value.to_owned(),
                            at: start + at,
                            depth,
                        });
                    }
                }
                let opens = matches!(event, Ok(Event::Start(_)));
                object = opens && raw.contains("xsi:type=\"object\"");
                depth += usize::from(opens);
            }
            Ok(Event::Text(_)) if object => {
                let value = raw.trim();
                if !value.is_empty() {
                    found.push(Name {
                        element: String::new(),
                        attribute: "object",
                        value: value.to_owned(),
                        at: start + raw.find(value).unwrap_or(0),
                        depth,
                    });
                }
            }
            Ok(Event::End(_)) => {
                object = false;
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) | Err(_) => return found,
            _ => {}
        }
    }
}

/// `name="value"` inside one tag: the value and its offset.
fn attribute_value<'a>(tag: &'a str, name: &str) -> Option<(usize, &'a str)> {
    tag.match_indices(name).find_map(|(at, _)| {
        if !tag[..at].ends_with(char::is_whitespace) {
            return None;
        }
        let rest = tag[at + name.len()..].trim_start().strip_prefix('=')?.trim_start();
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let value = &rest[1..1 + rest[1..].find(quote)?];
        Some((tag.len() - rest.len() + 1, value))
    })
}

/// The module name `registration.php` registers, with its offset.
fn registered(php: &str) -> Option<(usize, String)> {
    let after = php.find("ComponentRegistrar::MODULE")?;
    let open = after + php[after..].find(['\'', '"'])?;
    let quote = php[open..].chars().next()?;
    let length = php[open + 1..].find(quote)?;
    Some((open + 1, php[open + 1..open + 1 + length].to_owned()))
}

fn warning(text: &str, at: usize, length: usize, message: String) -> Diagnostic {
    let position = |offset: usize| {
        let before = &text[..offset];
        let line = before.matches('\n').count();
        let column = before[before.rfind('\n').map_or(0, |i| i + 1)..]
            .encode_utf16()
            .count();
        Position::new(line as u32, column as u32)
    };
    Diagnostic::new(
        Range::new(position(at), position(at + length)),
        Severity::Warning,
        message,
    )
}
