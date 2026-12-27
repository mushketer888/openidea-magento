//! Go-to-declaration and gutter markers for di.xml ⇄ PHP classes.

use crate::index::{ancestors, read_class as read_source};
use crate::model::{self, ModuleIndex, PluginDecl, Usages};
use crate::text;
use openidea_plugin::host;
use openidea_plugin::providers::{Document, LineMarker};
use openidea_plugin::{Location, Position, Range};
use std::collections::{BTreeMap, BTreeSet};

/// Gutter icons declared in `[[contributes.markerIcons]]`.
const XML_ICON: &str = "icons/xml.svg";
const METHOD_ICON: &str = "icons/method.svg";
const PLUGIN_ICON: &str = "icons/plugin.svg";
const UP_ICON: &str = "icons/up.svg";
const DOWN_ICON: &str = "icons/down.svg";
const UPDOWN_ICON: &str = "icons/updown.svg";
const WEBAPI_ICON: &str = "icons/webapi.svg";
// The same arrows with an "I": the declaration is an interface's.
const UP_I_ICON: &str = "icons/up-i.svg";
const DOWN_I_ICON: &str = "icons/down-i.svg";
const UPDOWN_I_ICON: &str = "icons/updown-i.svg";

/// Resolves the class reference at `at` in an XML document
/// (`preference`/`type`/`plugin type`).
pub fn xml_definition(
    index: &ModuleIndex,
    usages: Option<&Usages>,
    doc: &Document,
    at: Position,
) -> Vec<Location> {
    let offset = text::offset_of(&doc.text, at.line, at.character);
    let templates = template_locations(index, doc, offset);
    if !templates.is_empty() {
        return templates;
    }
    let Some((value, start, _)) = text::xml_string_at(&doc.text, offset) else {
        // A class written between tags: `xsi:type="object"`, `source_model`.
        let Some(name) = element_text(&doc.text, offset)
            .map(|t| t.split("::").next().unwrap_or(t).trim_start_matches('\\'))
        else {
            return Vec::new();
        };
        let declared = virtual_type_locations(usages, doc, name);
        if !declared.is_empty() {
            return declared;
        }
        return Some(name)
            .filter(|t| t.contains('\\'))
            .and_then(|fqn| class_location(index, doc, fqn))
            .into_iter()
            .collect();
    };
    let value = value.trim().to_owned();
    if let Some(usages) = usages {
        let layout = layout_locations(usages, doc, offset, start, &value);
        if !layout.is_empty() {
            return layout;
        }
    }
    if doc.text[..start - 1].ends_with("method=") {
        return method_location(index, doc, offset, &value)
            .into_iter()
            .collect();
    }
    if value.is_empty() {
        return Vec::new();
    }
    // `<observer name="x">`: where else the same event gets an observer `x`.
    if doc.path.ends_with("/events.xml")
        && doc.text[..start - 1].ends_with("name=")
        && element_at(&doc.text, offset)
            .is_some_and(|e| e.split_whitespace().next() == Some("<observer"))
        && let Some(event) = doc.text[..offset]
            .rsplit_once("<event ")
            .and_then(|(_, rest)| attribute_in(rest, "name"))
    {
        return usages
            .and_then(|u| u.observer_names.get(&format!("{event}/{value}")))
            .into_iter()
            .flatten()
            .filter(|d| !(d.path == doc.path && d.line == at.line))
            .map(|d| location(d.path.clone(), d.line))
            .collect();
    }
    // `<module name="X"/>` (sequence, routes.xml) leads to that module.
    if element_at(&doc.text, offset).is_some_and(|e| e.starts_with("<module "))
        && let Some(project) = host::project_of(&doc.path)
    {
        let found: Vec<Location> = model::module_dirs(index, &value)
            .into_iter()
            .map(|dir| format!("{dir}/etc/module.xml"))
            .filter(|path| project.exists(path).unwrap_or(false))
            .map(|path| location(path, 0))
            .collect();
        if !found.is_empty() {
            return found;
        }
    }

    // `<event name="customer_logout">` in events.xml: the places dispatching it.
    if doc.path.ends_with("/events.xml")
        && doc
            .text
            .lines()
            .nth(at.line as usize)
            .is_some_and(|l| l.trim_start().starts_with("<event "))
    {
        return usages
            .and_then(|u| u.events.get(&value))
            .into_iter()
            .flatten()
            .map(|d| location(d.path.clone(), d.line))
            .collect();
    }

    let declared = virtual_type_locations(usages, doc, &value);
    if !declared.is_empty() {
        return declared;
    }

    if value.contains('\\')
        && let Some(location) = class_location(index, doc, &value)
    {
        return vec![location];
    }
    Vec::new()
}

/// `method="…"` of an element naming its class in `class=` or `instance=`
/// (webapi.xml, crontab.xml, events.xml): the method, else the class.
fn method_location(
    index: &ModuleIndex,
    doc: &Document,
    offset: usize,
    method: &str,
) -> Option<Location> {
    let element = element_at(&doc.text, offset)?;
    let fqn = attribute_in(element, "class").or_else(|| attribute_in(element, "instance"))?;
    let fqn = fqn.trim_start_matches('\\');
    find_method(index, doc, fqn, method)
        .map(|(path, line)| location(path, line))
        .or_else(|| class_location(index, doc, fqn))
}

/// `$request->getRouteName()` where the declared type has no such method: the
/// method of the class di.xml prefers for that type. Declared methods are left
/// to the PHP language server.
fn preferred_method_locations(
    index: &ModuleIndex,
    usages: Option<&Usages>,
    doc: &Document,
    offset: usize,
) -> Vec<Location> {
    let Some((variable, method)) = method_call_at(&doc.text, offset) else {
        return Vec::new();
    };
    let Some(declared) = declared_type(&doc.text, variable, offset) else {
        return Vec::new();
    };
    let fqn = text::php_fqn(&doc.text, declared);
    let Some(project) = host::project_of(&doc.path) else {
        return Vec::new();
    };
    if read_source(index, &project, &fqn).is_none()
        || find_method(index, doc, &fqn, method).is_some()
    {
        return Vec::new();
    }
    let classes: BTreeSet<&str> = index
        .di
        .iter()
        .chain(usages.iter().flat_map(|u| &u.di))
        .flat_map(|f| &f.preferences)
        .filter(|p| p.from.trim_start_matches('\\') == fqn)
        .map(|p| p.to.trim_start_matches('\\'))
        .collect();
    classes
        .into_iter()
        .filter_map(|class| find_method(index, doc, class, method))
        .map(|(path, line)| location(path, line))
        .collect()
}

fn identifier(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `$x->method(` or `$this->x->method(` with the cursor on `method`: (`x`, `method`).
fn method_call_at(text: &str, offset: usize) -> Option<(&str, &str)> {
    let start = text[..offset].trim_end_matches(identifier).len();
    let end = text[offset..]
        .find(|c| !identifier(c))
        .map_or(text.len(), |i| offset + i);
    let method = &text[start..end];
    if method.is_empty() || !text[end..].trim_start().starts_with('(') {
        return None;
    }
    let receiver = text[..start].trim_end().strip_suffix("->")?.trim_end();
    let before = receiver.trim_end_matches(identifier);
    let variable = &receiver[before.len()..];
    let own = before.ends_with('$') && variable != "this";
    (!variable.is_empty() && (own || before.ends_with("$this->"))).then_some((variable, method))
}

/// The class written before `$variable`, the nearest one above `offset` first.
fn declared_type<'a>(text: &'a str, variable: &str, offset: usize) -> Option<&'a str> {
    let needle = format!("${variable}");
    let typed: Vec<(usize, &str)> = text
        .match_indices(&needle)
        .filter(|(i, _)| !text[i + needle.len()..].starts_with(identifier))
        .filter_map(|(i, _)| {
            let before = text[..i].trim_end();
            let name = before.trim_end_matches(|c| identifier(c) || c == '\\');
            let class = &before[name.len()..];
            class
                .starts_with(|c: char| c == '\\' || c.is_ascii_uppercase())
                .then_some((i, class))
        })
        .collect();
    typed
        .iter()
        .rev()
        .find(|(i, _)| *i < offset)
        .or_else(|| typed.first())
        .map(|(_, class)| *class)
}

/// Public methods of `fqn` and its ancestors: name → declaring class.
pub fn public_methods(index: &ModuleIndex, doc: &Document, fqn: &str) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let Some(project) = host::project_of(&doc.path) else {
        return found;
    };
    let Some((_, source)) = read_source(index, &project, fqn) else {
        return found;
    };
    let own = (fqn.to_owned(), String::new(), source.clone());
    for (class, _, text) in std::iter::once(own).chain(ancestors(index, &project, &source)) {
        let lines: Vec<&str> = text.lines().collect();
        for (name, line) in text::php_methods(&text) {
            let public = lines
                .get(line as usize)
                .is_some_and(|l| !l.contains("private ") && !l.contains("protected "));
            if public && !name.starts_with("__") {
                found.entry(name).or_insert_with(|| class.clone());
            }
        }
    }
    found
}

/// Where di.xml declares the virtual type `name`, empty if it is not one.
fn virtual_type_locations(usages: Option<&Usages>, doc: &Document, name: &str) -> Vec<Location> {
    usages
        .filter(|_| doc.path.ends_with("/di.xml"))
        .and_then(|u| u.virtual_types.get(name.trim_start_matches('\\')))
        .into_iter()
        .flatten()
        .map(|d| location(d.path.clone(), d.line))
        .collect()
}

/// The text between two tags around `offset`.
fn element_text(text: &str, offset: usize) -> Option<&str> {
    let start = text[..offset].rfind(['<', '>'])?;
    let end = offset + text[offset..].find(['<', '>'])?;
    (text[start..].starts_with('>') && text[end..].starts_with('<'))
        .then(|| text[start + 1..end].trim())
}

/// The tag around `offset`, from its `<` to the `>`.
fn element_at(text: &str, offset: usize) -> Option<&str> {
    let start = text[..offset].rfind('<')?;
    let end = text[offset..].find('>').map_or(text.len(), |i| offset + i);
    Some(&text[start..end])
}

/// Where `fqn`, or the nearest class it inherits from, declares `method`.
fn find_method(
    index: &ModuleIndex,
    doc: &Document,
    fqn: &str,
    method: &str,
) -> Option<(String, u32)> {
    let project = host::project_of(&doc.path)?;
    let declared = |path: String, text: &str| {
        text::php_methods(text)
            .into_iter()
            .find(|(name, _)| name == method)
            .map(|(_, line)| (path, line))
    };
    let (path, text) = read_source(index, &project, fqn)?;
    declared(path, &text).or_else(|| {
        ancestors(index, &project, &text)
            .into_iter()
            .find_map(|(_, path, text)| declared(path, &text))
    })
}

/// In layout XML: `referenceBlock` / `referenceContainer` (and `move`) names lead
/// to the declarations, `<update handle>` to the layout files of that name.
fn layout_locations(
    usages: &Usages,
    doc: &Document,
    offset: usize,
    start: usize,
    value: &str,
) -> Vec<Location> {
    let Some(element) = element_at(&doc.text, offset) else {
        return Vec::new();
    };
    let attribute = &doc.text[..start - 1];
    // The other area's declarations are never the target.
    let other = if doc.path.contains("/frontend") {
        "/adminhtml"
    } else if doc.path.contains("/adminhtml") {
        "/frontend"
    } else {
        "\0"
    };
    let reference = (element.starts_with("<referenceBlock")
        || element.starts_with("<referenceContainer"))
        && attribute.ends_with("name=")
        || element.starts_with("<move")
            && (attribute.ends_with("element=") || attribute.ends_with("destination="));
    if reference {
        return usages
            .blocks
            .get(value)
            .into_iter()
            .flatten()
            .filter(|d| !d.path.contains(other))
            .map(|d| location(d.path.clone(), d.line))
            .collect();
    }
    if element.starts_with("<update") && attribute.ends_with("handle=") {
        return usages
            .handles
            .get(value)
            .into_iter()
            .flatten()
            .filter(|path| !path.contains(other))
            .map(|path| location(path.clone(), 0))
            .collect();
    }
    Vec::new()
}

/// `Vendor_Module::path.phtml`: the module's template in the area of `doc`, or
/// in every area when `doc` belongs to none.
// ponytail: theme overrides in app/design and module-less `template="a.phtml"`
// are not resolved.
fn template_locations(index: &ModuleIndex, doc: &Document, offset: usize) -> Vec<Location> {
    let token = text::path_token_at(&doc.text, offset);
    let Some((module, file)) = token
        .split_once("::")
        .filter(|(_, f)| f.ends_with(".phtml"))
    else {
        return Vec::new();
    };
    let Some(project) = host::project_of(&doc.path) else {
        return Vec::new();
    };
    let areas = ["frontend", "adminhtml"];
    let own = areas.into_iter().find(|area| {
        doc.path.contains(&format!("/view/{area}/"))
            || doc.path.contains(&format!("/design/{area}/"))
    });
    let areas = match own {
        Some(area) => vec![area, "base"],
        None => vec!["frontend", "adminhtml", "base"],
    };
    let mut found = Vec::new();
    for dir in model::module_dirs(index, module) {
        for area in &areas {
            let path = format!("{dir}/view/{area}/templates/{file}");
            if project.exists(&path).unwrap_or(false) {
                found.push(location(path, 0));
            }
        }
    }
    found
}

/// In PHP: a `Vendor_Module::x.phtml` template, or the event name in
/// `dispatch('…')`, which leads to every events.xml subscribing to it.
pub fn php_definition(
    index: &ModuleIndex,
    usages: Option<&Usages>,
    doc: &Document,
    at: Position,
) -> Vec<Location> {
    let offset = text::offset_of(&doc.text, at.line, at.character);
    let templates = template_locations(index, doc, offset);
    if !templates.is_empty() {
        return templates;
    }
    let implemented = preferred_method_locations(index, usages, doc, offset);
    if !implemented.is_empty() {
        return implemented;
    }
    let Some((name, start, _)) = text::xml_string_at(&doc.text, offset) else {
        return Vec::new();
    };
    // `start` is past the opening quote; the call may put the name on its own line.
    if !doc.text[..start - 1].trim_end().ends_with("dispatch(") {
        return Vec::new();
    }
    usages
        .and_then(|u| u.observers.get(&name))
        .into_iter()
        .flatten()
        .map(|d| location(d.path.clone(), d.line))
        .collect()
}

/// Class file location (its declaration line).
pub fn class_location(index: &ModuleIndex, doc: &Document, fqn: &str) -> Option<Location> {
    // Factories and proxies are generated: open the class they are named after.
    let (fqn, (path, text)) = match read_class(index, doc, fqn) {
        Some(found) => (fqn, found),
        None => {
            let source = ["\\Proxy", "\\Interceptor", "Factory"]
                .iter()
                .find_map(|suffix| fqn.strip_suffix(suffix))?;
            (source, read_class(index, doc, source)?)
        }
    };
    let short = fqn.rsplit('\\').next().unwrap_or(fqn);
    let line = text::php_type_line(&text, short).unwrap_or(0);
    Some(location(path, line))
}

fn read_class(index: &ModuleIndex, doc: &Document, fqn: &str) -> Option<(String, String)> {
    read_source(index, &host::project_of(&doc.path)?, fqn)
}

fn location(path: String, line: u32) -> Location {
    Location {
        path,
        range: Range::new(Position::new(line, 0), Position::new(line, 0)),
    }
}

fn attribute_in(raw: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let start = raw.find(&key)? + key.len();
    let end = raw[start..].find('"')? + start;
    let value = raw[start..end].trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Markers in di.xml: every `preference`/`plugin` line opens its class.
pub fn xml_markers(index: &ModuleIndex, doc: &Document) -> Vec<LineMarker> {
    if host::setting_bool("markerXml") == Some(false) {
        return Vec::new();
    }
    let mut markers = Vec::new();
    let text = without_comments(&doc.text);
    let lines: Vec<&str> = text.lines().collect();
    for (line, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim_start();
        if !(trimmed.starts_with("<preference") || trimmed.starts_with("<plugin")) {
            continue;
        }
        // The tag may go on for several lines: `type` is often on the next one.
        let end = lines[line..].iter().position(|l| l.contains('>'));
        let tag = lines[line..=line + end.unwrap_or(0)].join(" ");
        let Some(fqn) = attribute_in(&tag, "type") else {
            continue;
        };
        if let Some(location) = class_location(index, doc, &fqn) {
            markers.push(LineMarker {
                line: line as u32,
                icon: Some("navigate".into()),
                tooltip: format!("Open {fqn}"),
                target: Some(location),
            });
        }
    }
    markers
}

/// `xml` with its comments emptied, the line numbers kept.
fn without_comments(xml: &str) -> String {
    let mut out = String::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find("-->")
            .map_or(rest.len(), |i| start + i + 3);
        out.extend(rest[start..end].chars().filter(|c| *c == '\n'));
        rest = &rest[end..];
    }
    out + rest
}

/// Whether some di.xml switches off, for `class`, the plugin declared in `path`:
/// a global one does, and one of the same area.
fn switched_off(
    project: &host::Project,
    order: Option<&str>,
    di: &[&model::DiFile],
    path: &str,
    plugin: &PluginDecl,
    class: &str,
) -> bool {
    di.iter()
        .filter(|f| ["", model::area(path)].contains(&model::area(&f.path)))
        .any(|f| {
            f.plugins.iter().any(|p| {
                p.disabled
                    && p.name == plugin.name
                    && (p.target == plugin.target || p.target == class)
            }) && load_rank(project, order, &f.path).is_some()
        })
}

/// Load position of the module owning the di.xml at `path`; `None` for a
/// disabled module. `order` is `app/etc/config.php`: without it all are equal.
fn load_rank(project: &host::Project, order: Option<&str>, path: &str) -> Option<usize> {
    let Some(order) = order else { return Some(0) };
    let name = path
        .split_once("/etc/")
        .and_then(|(dir, _)| project.read_file(&format!("{dir}/etc/module.xml")).ok())
        .and_then(|xml| model::parse_module_name(&xml));
    // `app/etc/di.xml` belongs to no module and loads first.
    let Some(name) = name else { return Some(0) };
    model::load_rank(order, &name)
}

/// Markers in a PHP class: its di.xml declarations, and the plugins intercepting its methods.
pub fn php_markers(
    index: &ModuleIndex,
    usages: Option<&Usages>,
    doc: &Document,
) -> Vec<LineMarker> {
    if host::setting_bool("markerPhp") == Some(false) {
        return Vec::new();
    }
    let project = match host::project_of(&doc.path) {
        Some(project) => project,
        None => return Vec::new(),
    };
    let root = project.root().unwrap_or_default();
    let order = project.read_file("app/etc/config.php").ok();
    let order = order.as_deref();
    let Some(fqn) = model::fqn_of_path(index, &root, &doc.path) else {
        return Vec::new();
    };
    let mut markers: Vec<LineMarker> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // Plugins target configuration type names: the class itself, plus any type it is
    // a preference *of* (interceptors of the original type still apply to it).
    let mut effective: Vec<&str> = vec![fqn.as_str()];
    let di: Vec<&model::DiFile> = index
        .di
        .iter()
        .chain(usages.into_iter().flat_map(|u| &u.di))
        .collect();
    for file in &di {
        for preference in &file.preferences {
            if preference.to == fqn && preference.from != fqn {
                effective.push(preference.from.as_str());
            }
        }
    }

    // Magento applies the plugins of parent classes and interfaces too.
    let parents = ancestors(index, &project, &doc.text);
    effective.extend(parents.iter().map(|(name, _, _)| name.as_str()));

    // The class line: preferences naming or replacing it, and plugins targeting it.
    let short = fqn.rsplit('\\').next().unwrap_or(&fqn);
    if let Some(line) = text::php_type_line(&doc.text, short) {
        for file in &di {
            for preference in &file.preferences {
                let (other, label) = if preference.to == fqn {
                    (&preference.from, "declared as a preference of")
                } else if preference.from == fqn {
                    (&preference.to, "replaced by the preference")
                } else {
                    continue;
                };
                if seen.insert((line, file.path.clone(), preference.line)) {
                    markers.push(LineMarker {
                        line,
                        icon: Some(XML_ICON.into()),
                        tooltip: format!("{label} {other} — {}", file.path),
                        target: Some(location(file.path.clone(), preference.line)),
                    });
                }
            }
            for plugin in file
                .plugins
                .iter()
                .filter(|p| effective.contains(&p.target.as_str()) && !p.disabled)
            {
                if seen.insert((line, file.path.clone(), plugin.target_line)) {
                    markers.push(LineMarker {
                        line,
                        icon: Some(XML_ICON.into()),
                        tooltip: format!("{} — {}", plugin.target, file.path),
                        target: Some(location(file.path.clone(), plugin.target_line)),
                    });
                }
                if !switched_off(&project, order, &di, &file.path, plugin, &fqn)
                    && let Some(location) = class_location(index, doc, &plugin.plugin)
                {
                    markers.push(LineMarker {
                        line,
                        icon: Some(PLUGIN_ICON.into()),
                        tooltip: format!(
                            "Intercepted by {} (sortOrder {})",
                            plugin.plugin, plugin.sort_order
                        ),
                        target: Some(location),
                    });
                }
            }
        }
    }

    // Every other XML naming the class (layout blocks, di.xml of packages). Same
    // icon as above, so the host merges them into one chooser.
    if let Some(line) = text::php_type_line(&doc.text, short) {
        for usage in usages
            .and_then(|u| u.classes.get(&fqn))
            .into_iter()
            .flatten()
        {
            if seen.insert((line, usage.path.clone(), usage.line)) {
                markers.push(LineMarker {
                    line,
                    icon: Some(XML_ICON.into()),
                    tooltip: format!("{} — {}", usage.tag, usage.path),
                    target: Some(location(usage.path.clone(), usage.line)),
                });
            }
        }
    }

    // Inside a plugin class: the class leads to the `<plugin>` declaring it,
    // each handler to the method it intercepts.
    let own: Vec<(&str, &PluginDecl)> = di
        .iter()
        .flat_map(|file| file.plugins.iter().map(move |p| (file.path.as_str(), p)))
        .filter(|(_, p)| p.plugin == fqn)
        .collect();
    if let Some(line) = text::php_type_line(&doc.text, short) {
        for &(path, plugin) in &own {
            markers.push(LineMarker {
                line,
                icon: Some(XML_ICON.into()),
                tooltip: format!("Plugin for {} — {path}", plugin.target),
                target: Some(location(path.to_owned(), plugin.line)),
            });
        }
    }
    for (name, line) in text::php_methods(&doc.text) {
        let Some((_, method)) = model::split_plugin_method(&name) else {
            continue;
        };
        for &(_, plugin) in &own {
            let Some((path, target_line)) = find_method(index, doc, &plugin.target, &method) else {
                continue;
            };
            if seen.insert((line, path.clone(), target_line)) {
                markers.push(LineMarker {
                    line,
                    icon: Some(METHOD_ICON.into()),
                    tooltip: format!("{}::{method}", plugin.target),
                    target: Some(location(path, target_line)),
                });
            }
        }
    }

    // Method lines: every before/around/after handler of the method. The host shows
    // one icon per line and a chooser when there are several targets.
    // A method declared here may be intercepted through a class inheriting it.
    // ponytail: a child overriding the method is not told apart.
    if let Some(heirs) = usages.and_then(|u| u.heirs.get(&fqn)) {
        effective.extend(heirs.iter().map(String::as_str));
    }
    let mut plugins: Vec<&PluginDecl> = di
        .iter()
        .flat_map(|file| file.plugins.iter().map(move |p| (&file.path, p)))
        .filter(|(path, p)| {
            effective.contains(&p.target.as_str())
                && !p.disabled
                && !switched_off(&project, order, &di, path, p, &fqn)
        })
        .map(|(_, p)| p)
        .collect();
    plugins.sort_by_key(|p| p.sort_order);
    let classes: Vec<_> = plugins
        .iter()
        .filter_map(|p| {
            let (path, text) = read_class(index, doc, &p.plugin)?;
            Some((*p, path, text::php_methods(&text)))
        })
        .collect();
    for (method, line) in text::php_methods(&doc.text) {
        // The webapi.xml routes calling this method, under any of its types.
        for name in &effective {
            let routes = usages.and_then(|u| u.services.get(&format!("{name}::{method}")));
            for route in routes.into_iter().flatten() {
                if seen.insert((line, route.path.clone(), route.line)) {
                    markers.push(LineMarker {
                        line,
                        icon: Some(WEBAPI_ICON.into()),
                        tooltip: format!("Web API route — {}", route.path),
                        target: Some(location(route.path.clone(), route.line)),
                    });
                }
            }
        }
        for prefix in ["before", "around", "after"] {
            let handler = model::plugin_method_name(prefix, &method);
            for (plugin, path, declared) in &classes {
                let Some((_, target_line)) = declared.iter().find(|(name, _)| *name == handler)
                else {
                    continue;
                };
                if seen.insert((line, path.clone(), *target_line)) {
                    markers.push(LineMarker {
                        line,
                        icon: Some(PLUGIN_ICON.into()),
                        tooltip: format!("{}::{handler}", plugin.plugin),
                        target: Some(location(path.clone(), *target_line)),
                    });
                }
            }
        }
    }

    // Down to the classes a `preference` puts in place of this one, or of an
    // interface this one is the preference of; the winner comes first.
    let bases: Vec<&str> = std::iter::once(fqn.as_str())
        .chain(
            di.iter()
                .flat_map(|file| &file.preferences)
                .filter(|p| p.to.trim_start_matches('\\') == fqn)
                .map(|p| p.from.trim_start_matches('\\')),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut candidates: Vec<_> = bases
        .iter()
        .flat_map(|base| preferred(&project, &di, base))
        .filter(|(_, class, _)| *class != fqn)
        .collect();
    candidates.sort_by_key(|(_, _, wins)| !wins);
    let down_icon = if is_interface(&doc.text) {
        DOWN_I_ICON
    } else {
        DOWN_ICON
    };
    for (area, class, wins) in candidates {
        let mut scope = if area.is_empty() {
            String::new()
        } else {
            format!(" ({area})")
        };
        if !wins {
            scope.push_str(" — ignored: another preference wins");
        }
        // Read the class and its ancestors once: a lookup per method would not
        // fit the 500 ms budget on a large interface.
        let Some((path, text)) = read_source(index, &project, &class) else {
            continue;
        };
        let above = ancestors(index, &project, &text);
        let mut declared = BTreeMap::new();
        for (path, text) in
            std::iter::once((&path, &text)).chain(above.iter().map(|(_, p, t)| (p, t)))
        {
            for (method, line) in text::php_methods(text) {
                declared.entry(method).or_insert((path.clone(), line));
            }
        }
        for (method, line) in inheritable_methods(&doc.text) {
            let Some((path, target_line)) = declared.get(&method).cloned() else {
                continue;
            };
            // Not overridden: the preference runs the method written here, or
            // one this class inherits too, which is no way down.
            if path != doc.path
                && !parents.iter().any(|(_, parent, _)| *parent == path)
                && seen.insert((line, path.clone(), target_line))
            {
                markers.push(LineMarker {
                    line,
                    icon: Some(down_icon.into()),
                    tooltip: format!("Preference {class}::{method}{scope}"),
                    target: Some(location(path, target_line)),
                });
            }
        }
    }

    // Up to every declaration a method overrides or implements, nearest first;
    // the host offers a chooser for several. Added last, so on a shared line
    // the other icon stays.
    let inherited: Vec<_> = parents
        .iter()
        .map(|(name, path, text)| {
            let mut declared = inheritable_methods(text);
            declared.extend(text::doc_methods(text));
            (name, path, is_interface(text), declared)
        })
        .collect();
    for (method, line) in inheritable_methods(&doc.text) {
        let found: Vec<_> = inherited
            .iter()
            .filter_map(|(name, path, interface, declared)| {
                let (_, target_line) = declared.iter().find(|(other, _)| *other == method)?;
                Some((name, path, *interface, *target_line))
            })
            .collect();
        // One icon per line, or the host would split the menu.
        let icon = if found.iter().all(|(_, _, interface, _)| *interface) {
            UP_I_ICON
        } else {
            UP_ICON
        };
        for (name, path, _, target_line) in found {
            markers.push(LineMarker {
                line,
                icon: Some(icon.into()),
                tooltip: format!("Overrides or implements {name}::{method}"),
                target: Some(location((*path).clone(), target_line)),
            });
        }
    }
    // A line leading both ways gets one icon, so one menu: the host merges
    // markers of the same icon.
    let lines_with = |icons: [&str; 2]| -> BTreeSet<u32> {
        let found = markers
            .iter()
            .filter(|m| m.icon.as_deref().is_some_and(|i| icons.contains(&i)));
        found.map(|m| m.line).collect()
    };
    let both = &lines_with([UP_ICON, UP_I_ICON]) & &lines_with([DOWN_ICON, DOWN_I_ICON]);
    let interfaces = lines_with([UP_I_ICON, DOWN_I_ICON]);
    for marker in &mut markers {
        let arrows = [UP_ICON, UP_I_ICON, DOWN_ICON, DOWN_I_ICON];
        let arrow = marker.icon.as_deref().is_some_and(|i| arrows.contains(&i));
        if arrow && both.contains(&marker.line) {
            let icon = if interfaces.contains(&marker.line) {
                UPDOWN_I_ICON
            } else {
                UPDOWN_ICON
            };
            marker.icon = Some(icon.into());
        }
    }
    markers
}

fn is_interface(text: &str) -> bool {
    text.lines()
        .any(|l| l.trim_start().starts_with("interface "))
}

/// Every class a `preference` names for `fqn`, per area ("" is global), and
/// whether Magento creates it. With `app/etc/config.php` the module loaded last
/// wins, as in Magento; without it the order is unknown and all of them do.
fn preferred(
    project: &host::Project,
    di: &[&model::DiFile],
    fqn: &str,
) -> BTreeSet<(String, String, bool)> {
    let order = project.read_file("app/etc/config.php").ok();
    let clean = |class: &str| class.trim_start_matches('\\').to_owned();
    // (area, from, to, rank)
    let mut all: Vec<(&str, String, String, usize)> = Vec::new();
    let mut wanted = vec![fqn.to_owned()];
    // Preferences chain (A → B → C); the list is short, so five steps are plenty.
    for _ in 0..5 {
        let mut next = Vec::new();
        for file in di {
            for p in &file.preferences {
                if !wanted.contains(&clean(&p.from)) {
                    continue;
                }
                let Some(rank) = load_rank(project, order.as_deref(), &file.path) else {
                    continue;
                };
                let area = model::area(&file.path);
                next.push(clean(&p.to));
                all.push((area, clean(&p.from), clean(&p.to), rank));
            }
        }
        wanted = next;
    }
    let step = |area: &str, from: &str| -> Vec<String> {
        let mut found: Vec<_> = all.iter().filter(|p| p.0 == area && p.1 == from).collect();
        if found.is_empty() {
            found = all
                .iter()
                .filter(|p| p.0.is_empty() && p.1 == from)
                .collect();
        }
        if order.is_some() {
            found.sort_by_key(|p| p.3);
            found.drain(..found.len().saturating_sub(1));
        }
        found.into_iter().map(|p| p.2.clone()).collect()
    };
    let mut result = BTreeSet::new();
    // Every area: one may only override a class further down the chain.
    let areas: BTreeSet<&str> = all.iter().map(|p| p.0).collect();
    for area in areas {
        let mut classes = step(area, fqn);
        for _ in 0..5 {
            classes = classes
                .into_iter()
                .flat_map(|class| {
                    let further = step(area, &class);
                    if further.is_empty() {
                        vec![class]
                    } else {
                        further
                    }
                })
                .collect();
        }
        result.extend(classes.into_iter().map(|class| (area.to_owned(), class)));
    }
    all.iter()
        .map(|(area, _, to, _)| {
            let wins = result.contains(&(area.to_string(), to.clone()));
            (area.to_string(), to.clone(), wins)
        })
        .collect()
}

/// Methods a subclass can override: no constructors, no private ones, and no
/// "function" mentioned in a comment.
fn inheritable_methods(text: &str) -> Vec<(String, u32)> {
    let lines: Vec<&str> = text.lines().collect();
    let modifiers = [
        "public",
        "protected",
        "abstract",
        "final",
        "static",
        "function",
    ];
    text::php_methods(text)
        .into_iter()
        .filter(|(name, line)| {
            let declaration = lines[*line as usize].trim_start();
            name != "__construct"
                && modifiers.iter().any(|word| declaration.starts_with(word))
                && !declaration.contains("private ")
        })
        .collect()
}
