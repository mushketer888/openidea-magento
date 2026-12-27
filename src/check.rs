//! Inspections of the edited document.

use crate::index;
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
                || (file == "system.xml" && n.attribute == "model")
        })
        .filter(|n| {
            let fqn = n.value.trim_start_matches('\\');
            // ponytail: virtual types added elsewhere since the last index
            // reload are reported until the next one.
            let fqn = fqn.split("::").next().unwrap_or(fqn);
            !declared.contains(&n.value.as_str())
                && !usages.virtual_types.contains_key(fqn)
                && !exists(project, index, fqn)
        })
        .map(|n| {
            let message = format!("Class or virtual type {} does not exist", n.value);
            warning(&doc.text, n.at, n.value.len(), message)
        })
        .collect()
}

/// The module owning `di_path` and the modules its `<sequence>` names; `None`
/// for `app/etc/di.xml`, which belongs to no module.
fn module_of(project: &host::Project, di_path: &str) -> Option<(String, Vec<String>)> {
    let (dir, _) = di_path.split_once("/etc/")?;
    module_xml(project, dir)
}

fn module_xml(project: &host::Project, dir: &str) -> Option<(String, Vec<String>)> {
    let xml = project.read_file(&format!("{dir}/etc/module.xml")).ok()?;
    let mut names = xml_names(&xml)
        .into_iter()
        .filter(|n| n.element == "module" && n.attribute == "name")
        .map(|n| n.value);
    Some((names.next()?, names.collect()))
}

/// Whether `from` loads after `to` because of `<sequence>`, directly or not.
// ponytail: only app/code modules are followed past the first step.
fn follows(project: &host::Project, index: &ModuleIndex, from: &[String], to: &str) -> bool {
    let mut queue = from.to_vec();
    let mut next = 0;
    while next < queue.len() && next < 50 {
        if queue[next] == to {
            return true;
        }
        if let Some(module) = index.modules.iter().find(|m| m.name == queue[next])
            && let Some((_, sequence)) = module_xml(project, &module.dir)
        {
            for name in sequence {
                if !queue.contains(&name) {
                    queue.push(name);
                }
            }
        }
        next += 1;
    }
    false
}

/// In di.xml: two non-Magento modules replacing the same type without a
/// `<sequence>` between them or with one silently losing.
pub fn preference_conflicts(
    project: &host::Project,
    index: &ModuleIndex,
    usages: &Usages,
    doc: &Document,
) -> Vec<Diagnostic> {
    if !doc.path.ends_with("/di.xml") {
        return Vec::new();
    }
    // Overriding Magento's own preference is the normal case, not a conflict.
    let custom = |name: &str| !name.starts_with("Magento_");
    let Some((own, sequence)) = module_of(project, &doc.path).filter(|m| custom(&m.0)) else {
        return Vec::new();
    };
    let area = |path: &str| path.split_once("/etc/").map(|(_, rest)| rest.to_owned());
    let order = project.read_file("app/etc/config.php").ok();
    let rank = |name: &str| order.as_deref().and_then(|o| model::load_rank(o, name));
    if order.is_some() && rank(&own).is_none() {
        return Vec::new();
    }
    let clean = |class: &str| class.trim_start_matches('\\').to_owned();
    let mut found = Vec::new();
    let names = xml_names(&doc.text);
    for n in names
        .iter()
        .filter(|n| n.element == "preference" && n.attribute == "for")
    {
        let from = clean(&n.value);
        let to = names
            .iter()
            .find(|o| o.tag == n.tag && o.attribute == "type")
            .map(|o| clean(&o.value));
        for file in index.di.iter().chain(&usages.di) {
            if doc.path.ends_with(&file.path) || area(&file.path) != area(&doc.path) {
                continue;
            }
            let Some(rival) = file
                .preferences
                .iter()
                .find(|p| clean(&p.from) == from && Some(clean(&p.to)) != to)
            else {
                continue;
            };
            let Some((other, theirs)) = module_of(project, &file.path).filter(|m| custom(&m.0))
            else {
                continue;
            };
            if (order.is_some() && rank(&other).is_none())
                || follows(project, index, &sequence, &other)
                || follows(project, index, &theirs, &own)
            {
                continue;
            }
            let verdict = match (rank(&own), rank(&other)) {
                (Some(a), Some(b)) if a < b => "this preference is ignored",
                (Some(_), Some(_)) => "this preference wins only by load order",
                _ => "no <sequence> says which one wins",
            };
            let message = format!(
                "{other} also replaces {from} (with {}); {verdict}",
                clean(&rival.to)
            );
            found.push(warning(&doc.text, n.at, n.value.len(), message));
        }
    }
    found
}

/// In di.xml: disabling a plugin that is not declared, and taking a plugin name
/// another file already uses for the same type.
pub fn plugin_names(
    project: &host::Project,
    index: &ModuleIndex,
    usages: &Usages,
    doc: &Document,
) -> Vec<Diagnostic> {
    // Without the packages' di.xml their plugins cannot be told from typos.
    if !doc.path.ends_with("/di.xml") || usages.di.is_empty() {
        return Vec::new();
    }
    let names = xml_names(&doc.text);
    let value = |tag: usize, attribute: &str| {
        names
            .iter()
            .find(|n| n.tag == tag && n.attribute == attribute)
    };
    let mut found = Vec::new();
    let mut target = "";
    let mut here: Vec<(&str, &str)> = Vec::new();
    for n in &names {
        if n.depth == 1 && n.attribute == "name" {
            target = n.value.trim_start_matches('\\');
        }
        if n.element != "plugin" || n.attribute != "name" {
            continue;
        }
        let name = n.value.as_str();
        let declared = || {
            index
                .di
                .iter()
                .chain(&usages.di)
                .flat_map(|f| f.plugins.iter().map(move |p| (f.path.as_str(), p)))
                .filter(|(_, p)| p.name == name)
        };
        let class = value(n.tag, "type").map(|t| t.value.trim_start_matches('\\'));
        let disabled = value(n.tag, "disabled").is_some_and(|d| d.value == "true");
        let message = match class {
            None if disabled => {
                // The plugin may be declared for a parent of the target.
                let Some((_, source)) = index::read_class(index, project, target) else {
                    continue;
                };
                let mut types: Vec<String> = index::ancestors(index, project, &source)
                    .into_iter()
                    .map(|(fqn, _, _)| fqn)
                    .collect();
                types.push(target.to_owned());
                if declared().any(|(_, p)| types.contains(&p.target)) {
                    continue;
                }
                format!("No plugin named {name} is declared for {target}")
            }
            Some(class) if !disabled => {
                let repeated = here.contains(&(target, name));
                here.push((target, name));
                let other = declared().find(|(path, p)| {
                    !doc.path.ends_with(path)
                        && areas_meet(&doc.path, path)
                        && p.target == target
                        && p.plugin.trim_start_matches('\\') != class
                        && !p.disabled
                });
                match other {
                    Some((path, p)) => {
                        format!(
                            "Plugin name {name} is already used by {} in {path}",
                            p.plugin
                        )
                    }
                    None if repeated => format!("Plugin name {name} is used twice"),
                    None => continue,
                }
            }
            _ => continue,
        };
        found.push(warning(&doc.text, n.at, name.len(), message));
    }
    found
}

/// In events.xml: disabling an observer nobody declares for that event.
pub fn observer_names(usages: &Usages, doc: &Document) -> Vec<Diagnostic> {
    // Without the packages' XML their observers cannot be told from typos.
    if !doc.path.ends_with("/events.xml") || usages.di.is_empty() {
        return Vec::new();
    }
    let names = xml_names(&doc.text);
    let has = |tag: usize, attribute: &str| {
        names
            .iter()
            .any(|n| n.tag == tag && n.attribute == attribute)
    };
    let disabled = |tag: usize| {
        names
            .iter()
            .any(|n| n.tag == tag && n.attribute == "disabled" && n.value == "true")
    };
    let mut event = "";
    let mut found = Vec::new();
    for n in names.iter().filter(|n| n.attribute == "name") {
        if n.element == "event" {
            event = &n.value;
        }
        if n.element == "observer"
            && !has(n.tag, "instance")
            && disabled(n.tag)
            && !usages
                .observer_names
                .contains_key(&format!("{event}/{}", n.value))
        {
            let message = format!("No observer named {} is declared for {event}", n.value);
            found.push(warning(&doc.text, n.at, n.value.len(), message));
        }
    }
    found
}

/// Whether Magento can load both di.xml files at once: the same area, or one
/// of them global.
fn areas_meet(a: &str, b: &str) -> bool {
    fn area(path: &str) -> &str {
        path.rsplit_once("etc/")
            .and_then(|(_, rest)| rest.split_once('/'))
            .map_or("", |(area, _)| area)
    }
    let (a, b) = (area(a), area(b));
    a.is_empty() || b.is_empty() || a == b
}

/// Whether `fqn` may exist: `true` also when there is no way to tell.
fn exists(project: &host::Project, index: &ModuleIndex, fqn: &str) -> bool {
    // Names without a namespace are virtual types or PHP's own classes.
    if !fqn.contains('\\')
        || [
            "Extension",
            "ExtensionInterface",
            "ExtensionFactory",
            "ExtensionInterfaceFactory",
        ]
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
        // The setup application is autoloaded by the root composer.json.
        if name.starts_with("Magento\\Setup\\") {
            candidates.push(format!("setup/src/{}.php", name.replace('\\', "/")));
        }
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
        && index
            .psr4
            .iter()
            .any(|p| p.prefix == "Magento\\Framework\\");
    !(known || ours || magento)
}

struct Name {
    element: String,
    /// `object` and `model` name the text of `xsi:type="object"` and of
    /// system.xml `*_model` elements.
    attribute: &'static str,
    value: String,
    at: usize,
    depth: usize,
    /// Offset of the element, shared by its attributes.
    tag: usize,
}

/// The attribute values and object arguments of `xml`, outside comments.
fn xml_names(xml: &str) -> Vec<Name> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut found = Vec::new();
    let mut depth = 0;
    let mut text_of = None;
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event();
        let end = reader.buffer_position() as usize;
        let raw = xml.get(start..end).unwrap_or_default();
        match event {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                let element =
                    String::from_utf8_lossy(e.name().as_ref().as_bytes()).to_ascii_lowercase();
                for attribute in ["name", "for", "type", "class", "instance", "disabled"] {
                    if let Some((at, value)) = attribute_value(raw, attribute) {
                        found.push(Name {
                            element: element.clone(),
                            attribute,
                            value: value.to_owned(),
                            at: start + at,
                            depth,
                            tag: start,
                        });
                    }
                }
                let opens = matches!(event, Ok(Event::Start(_)));
                text_of = if !opens {
                    None
                } else if raw.contains("xsi:type=\"object\"") {
                    Some("object")
                } else {
                    ["source_model", "backend_model", "frontend_model"]
                        .contains(&element.as_str())
                        .then_some("model")
                };
                depth += usize::from(opens);
            }
            Ok(Event::Text(_)) if let Some(attribute) = text_of => {
                let value = raw.trim();
                if !value.is_empty() {
                    found.push(Name {
                        element: String::new(),
                        attribute,
                        value: value.to_owned(),
                        at: start + raw.find(value).unwrap_or(0),
                        depth,
                        tag: start,
                    });
                }
            }
            Ok(Event::End(_)) => {
                text_of = None;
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
        let rest = tag[at + name.len()..]
            .trim_start()
            .strip_prefix('=')?
            .trim_start();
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
