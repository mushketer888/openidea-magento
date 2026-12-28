//! Project model: Magento detection, module index, di.xml parsing,
//! FQN ⇄ file resolution.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Bumped when parsing changes, so that stored indexes are built again.
pub const FORMAT: u32 = 1;

/// The area of a `…/etc/<area>/file.xml` path, "" when global.
pub fn area(path: &str) -> &str {
    path.rsplit_once("/etc/")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map_or("", |(area, _)| area)
}

/// `vendor/magento/framework`, `vendor/mage-os/framework` or the git layout.
pub const FRAMEWORK_MARKERS: [&str; 3] = [
    "vendor/magento/framework",
    "vendor/mage-os/framework",
    "lib/internal/Magento/Framework",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Module {
    /// `Vendor_Module`.
    pub name: String,
    /// Project-relative directory (`app/code/Acme/Shop`).
    pub dir: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModuleIndex {
    #[serde(default)]
    pub format: u32,
    pub root: String,
    pub modules: Vec<Module>,
    /// PSR-4 prefixes from `vendor/composer/installed.json`, longest first.
    pub psr4: Vec<Psr4>,
    /// Project-relative di.xml paths with their parsed declarations.
    pub di: Vec<DiFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Psr4 {
    /// Composer namespace prefix, e.g. `Magento\Framework\`.
    pub prefix: String,
    /// Absolute base directory of the package.
    pub base: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiFile {
    /// Project-relative path (`app/code/Acme/Shop/etc/di.xml`).
    pub path: String,
    pub preferences: Vec<PreferenceDecl>,
    pub plugins: Vec<PluginDecl>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreferenceDecl {
    pub from: String,
    pub to: String,
    /// 0-based line of the `<preference` element.
    pub line: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginDecl {
    pub target: String,
    /// `name` attribute (`acme.price`).
    pub name: String,
    pub plugin: String,
    pub sort_order: i32,
    pub disabled: bool,
    /// 0-based line of the `<plugin` element.
    pub line: u32,
    /// 0-based line of the enclosing `<type` element.
    pub target_line: u32,
}

/// Whether `root` is a Magento project root.
pub fn is_magento_root(exists: impl Fn(&str) -> bool) -> bool {
    FRAMEWORK_MARKERS.iter().any(|m| exists(m))
}

/// `Vendor_Module` → `Vendor\Module`.
pub fn module_namespace(module: &str) -> Option<String> {
    let (vendor, name) = module.split_once('_')?;
    (!vendor.is_empty() && !name.is_empty()).then(|| format!("{vendor}\\{name}"))
}

/// FQN → project-relative directory of the owning app/code module.
pub fn app_code_dir<'a>(index: &'a ModuleIndex, fqn: &str) -> Option<&'a Module> {
    let mut best: Option<&Module> = None;
    for module in &index.modules {
        let Some(ns) = module_namespace(&module.name) else {
            continue;
        };
        if fqn == ns || fqn.starts_with(&format!("{ns}\\")) {
            let better =
                best.is_none_or(|b| ns.len() > module_namespace(&b.name).map_or(0, |n| n.len()));
            if better {
                best = Some(module);
            }
        }
    }
    best
}

/// Candidate file paths for an FQN: project-relative `app/code` path first, then
/// absolute PSR-4 paths.
/// Where the module `Vendor_Module` lives: an app/code module, else the Composer
/// package owning the `Vendor\Module\` namespace.
pub fn module_dirs(index: &ModuleIndex, name: &str) -> Vec<String> {
    if let Some(module) = index.modules.iter().find(|m| m.name == name) {
        return vec![module.dir.clone()];
    }
    let namespace = format!("{}\\", name.replacen('_', "\\", 1));
    index
        .psr4
        .iter()
        .filter(|p| p.prefix == namespace)
        .map(|p| p.base.trim_end_matches(['/', '\\']).to_owned())
        .collect()
}

pub fn class_candidates(index: &ModuleIndex, fqn: &str) -> Vec<String> {
    let fqn = fqn.trim_start_matches('\\');
    let mut out = Vec::new();
    if let Some(module) = app_code_dir(index, fqn)
        && let Some(ns) = module_namespace(&module.name)
        && let Some(rest) = fqn.strip_prefix(&ns)
    {
        let rest = rest.trim_start_matches('\\').replace('\\', "/");
        if !rest.is_empty() {
            out.push(format!("{}/{rest}.php", module.dir));
        }
    }
    for psr in index.psr4.iter().filter(|p| fqn.starts_with(&p.prefix)) {
        let rest = fqn[psr.prefix.len()..].replace('\\', "/");
        if !rest.is_empty() {
            out.push(format!(
                "{}/{rest}.php",
                psr.base.trim_end_matches(['/', '\\'])
            ));
        }
    }
    out
}

/// Parses a `di.xml` document into preferences and plugin declarations, with lines.
pub fn parse_di(xml: &str) -> (Vec<PreferenceDecl>, Vec<PluginDecl>) {
    let mut preferences = Vec::new();
    let mut plugins = Vec::new();
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut current_target: Option<(String, u32)> = None;
    let mut line = 0u32;
    let mut line_start = 0usize;
    let raw = xml.as_bytes();
    loop {
        let position = reader.buffer_position() as usize;
        while line_start < position && line_start < raw.len() {
            if raw[line_start] == b'\n' {
                line += 1;
            }
            line_start += 1;
        }
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e)) => {
                let name = e.name().as_ref().to_ascii_lowercase();
                let attr = |key: &str| {
                    e.attributes()
                        .flatten()
                        .find(|a| a.key.as_ref() == key)
                        .and_then(|a| {
                            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|v| v.into_owned())
                        })
                };
                // Magento accepts `\Vendor\Class` as well as `Vendor\Class`.
                let class = |key: &str| attr(key).map(|v| v.trim_start_matches('\\').to_owned());
                match name.as_str() {
                    "preference" => {
                        if let (Some(from), Some(to)) = (class("for"), class("type")) {
                            preferences.push(PreferenceDecl { from, to, line });
                        }
                    }
                    "type" => {
                        if let Some(target) = class("name") {
                            current_target = Some((target, line));
                        }
                    }
                    "plugin" => {
                        let plugin = class("type");
                        let disabled =
                            attr("disabled").is_some_and(|v| v.eq_ignore_ascii_case("true"));
                        // Disabling names no class: `plugin` is then empty.
                        if let Some((target, target_line)) = current_target.clone()
                            && (plugin.is_some() || disabled)
                        {
                            plugins.push(PluginDecl {
                                target,
                                name: attr("name").unwrap_or_default(),
                                plugin: plugin.unwrap_or_default(),
                                sort_order: attr("sortOrder")
                                    .and_then(|v| v.trim().parse::<i32>().ok())
                                    .unwrap_or(0),
                                disabled,
                                line,
                                target_line,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(quick_xml::events::Event::End(e)) => {
                if e.name().as_ref().eq_ignore_ascii_case("type") {
                    current_target = None;
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    (preferences, plugins)
}

/// Class name → the XML elements naming it in an attribute, across the project.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usages {
    /// The event search failed, as when the project is closed meanwhile.
    #[serde(skip)]
    pub partial: bool,
    /// Virtual type name → its `<virtualType>` declarations.
    pub virtual_types: BTreeMap<String, Vec<Dispatch>>,
    #[serde(default)]
    pub format: u32,
    pub root: String,
    pub classes: BTreeMap<String, Vec<Usage>>,
    /// Event name → the `dispatch(` calls naming it.
    pub events: BTreeMap<String, Vec<Dispatch>>,
    /// Event name → its `<event>` declarations in events.xml.
    pub observers: BTreeMap<String, Vec<Dispatch>>,
    /// `event/observer` → the events.xml declarations giving it a class.
    pub observer_names: BTreeMap<String, Vec<Dispatch>>,
    /// Preferences and plugins declared by packages in `vendor/`.
    pub di: Vec<DiFile>,
    /// `Class::method` → the webapi.xml routes calling it.
    pub services: BTreeMap<String, Vec<Dispatch>>,
    /// Layout block or container name → its declarations.
    pub blocks: BTreeMap<String, Vec<Dispatch>>,
    /// Layout handle → the files of that name.
    pub handles: BTreeMap<String, Vec<String>>,
    /// Class → plugin targets that inherit from it.
    pub heirs: BTreeMap<String, Vec<String>>,
}

impl Usages {
    /// Drops what the `app/` file at `path` contributed.
    pub fn forget(&mut self, path: &str) {
        let kept = |other: &str| other != path;
        for map in [
            &mut self.virtual_types,
            &mut self.observers,
            &mut self.observer_names,
            &mut self.services,
            &mut self.blocks,
        ] {
            map.retain(|_, list| {
                list.retain(|d| kept(&d.path));
                !list.is_empty()
            });
        }
        self.classes.retain(|_, list| {
            list.retain(|u| kept(&u.path));
            !list.is_empty()
        });
        self.handles.retain(|_, list| {
            list.retain(|p| kept(p));
            !list.is_empty()
        });
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dispatch {
    pub path: String,
    /// 0-based line of the call.
    pub line: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub path: String,
    /// 0-based line of the element.
    pub line: u32,
    /// Element name: `block`, `preference`, `type`, …
    pub tag: String,
}

/// The literal event name of the first `dispatch(` in `php`, if it is one.
/// Names built at run time (`$prefix . '_save_after'`) have none.
pub fn dispatched_event(php: &str) -> Option<&str> {
    let args = php[php.find("dispatch(")? + "dispatch(".len()..].trim_start();
    let quote = args.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let (name, rest) = args[1..].split_once(quote)?;
    let literal = !rest.trim_start().starts_with('.')
        && !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    literal.then_some(name)
}

/// Records every attribute of `xml` that holds a namespaced class name, the
/// events an events.xml subscribes to, webapi.xml service methods and layout
/// block, container and handle names.
pub fn collect_usages(usages: &mut Usages, path: &str, xml: &str) {
    let layout = path.contains("/layout/") || path.contains("/page_layout/");
    if path.contains("/layout/")
        && let Some(handle) = path.rsplit('/').next().and_then(|f| f.strip_suffix(".xml"))
    {
        usages
            .handles
            .entry(handle.to_owned())
            .or_default()
            .push(path.to_owned());
    }
    let mut reader = quick_xml::Reader::from_str(xml);
    let (mut line, mut counted) = (0u32, 0usize);
    let mut event = String::new();
    loop {
        let position = (reader.buffer_position() as usize).min(xml.len());
        line += xml.as_bytes()[counted..position]
            .iter()
            .filter(|b| **b == b'\n')
            .count() as u32;
        counted = position;
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e)) => {
                let tag = e.name().as_ref().to_owned();
                let (mut class_attr, mut method_attr) = (None, None);
                for a in e.attributes().flatten() {
                    let Ok(value) = a.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                        continue;
                    };
                    if tag == "virtualType" && a.key.as_ref() == "name" {
                        let declaration = Dispatch {
                            path: path.to_owned(),
                            line,
                        };
                        usages
                            .virtual_types
                            .entry(value.trim().trim_start_matches('\\').to_owned())
                            .or_default()
                            .push(declaration);
                    }
                    match a.key.as_ref() {
                        "class" => class_attr = Some(value.trim().to_owned()),
                        "method" => method_attr = Some(value.trim().to_owned()),
                        "name" if layout && (tag == "block" || tag == "container") => {
                            let declaration = Dispatch {
                                path: path.to_owned(),
                                line,
                            };
                            usages
                                .blocks
                                .entry(value.trim().to_owned())
                                .or_default()
                                .push(declaration);
                        }
                        _ => {}
                    }
                    if path.ends_with("/events.xml")
                        && e.name().as_ref() == "event"
                        && a.key.as_ref() == "name"
                    {
                        let declaration = Dispatch {
                            path: path.to_owned(),
                            line,
                        };
                        usages
                            .observers
                            .entry(value.trim().to_owned())
                            .or_default()
                            .push(declaration);
                    }
                    let class = value.trim().trim_start_matches('\\');
                    if class.contains('\\')
                        && class
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '\\')
                    {
                        usages
                            .classes
                            .entry(class.to_owned())
                            .or_default()
                            .push(Usage {
                                path: path.to_owned(),
                                line,
                                tag: e.name().as_ref().to_owned(),
                            });
                    }
                }
                if path.ends_with("/events.xml") {
                    let get = |key: &str| {
                        e.attributes()
                            .flatten()
                            .find(|a| a.key.as_ref() == key)
                            .and_then(|a| {
                                a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()
                            })
                            .map(|v| v.trim().to_owned())
                    };
                    if tag == "event" {
                        event = get("name").unwrap_or_default();
                    } else if tag == "observer"
                        && get("instance").is_some()
                        && let Some(name) = get("name")
                    {
                        let declaration = Dispatch {
                            path: path.to_owned(),
                            line,
                        };
                        usages
                            .observer_names
                            .entry(format!("{event}/{name}"))
                            .or_default()
                            .push(declaration);
                    }
                }
                if tag == "service"
                    && path.ends_with("/webapi.xml")
                    && let (Some(class), Some(method)) = (class_attr, method_attr)
                {
                    let key = format!("{}::{method}", class.trim_start_matches('\\'));
                    usages.services.entry(key).or_default().push(Dispatch {
                        path: path.to_owned(),
                        line,
                    });
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

/// PSR-4 prefixes from `vendor/composer/installed.json` (composer 2 format).
pub fn parse_installed_json(json: &str, root: &str) -> Vec<Psr4> {
    #[derive(Deserialize)]
    struct Installed {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        #[serde(default)]
        name: String,
        #[serde(rename = "install-path", default)]
        install_path: Option<String>,
        #[serde(default)]
        autoload: Option<Autoload>,
    }
    #[derive(Deserialize)]
    struct Autoload {
        #[serde(rename = "psr-4", default)]
        psr4: BTreeMap<String, serde_json::Value>,
    }
    let packages = match serde_json::from_str::<Installed>(json) {
        Ok(i) => i.packages,
        Err(_) => {
            #[derive(Deserialize)]
            struct Legacy(Vec<Package>);
            match serde_json::from_str::<Legacy>(json) {
                Ok(Legacy(p)) => p,
                Err(_) => return Vec::new(),
            }
        }
    };
    let root = root.trim_end_matches(['/', '\\']);
    let mut out = Vec::new();
    for package in packages {
        let Some(autoload) = package.autoload else {
            continue;
        };
        if autoload.psr4.is_empty() {
            continue;
        }
        let base = match package.install_path.as_deref() {
            Some(p) if !p.is_empty() => {
                let cleaned = p.trim_end_matches(['/', '\\']);
                if cleaned.starts_with('/') || cleaned.contains(':') {
                    cleaned.to_owned()
                } else {
                    normalize(&format!("{root}/vendor/composer/{cleaned}"))
                }
            }
            _ => format!("{root}/vendor/{}", package.name),
        };
        for (prefix, dirs) in &autoload.psr4 {
            if prefix.is_empty() {
                continue;
            }
            // Composer allows one directory or a list of them.
            let dirs = match dirs {
                serde_json::Value::Array(list) => list.iter().collect(),
                one => vec![one],
            };
            for dir in dirs.iter().filter_map(|d| d.as_str()) {
                let dir = dir.trim_start_matches("./").trim_matches('/');
                out.push(Psr4 {
                    prefix: prefix.clone(),
                    base: if dir.is_empty() || dir == "." {
                        base.clone()
                    } else {
                        format!("{base}/{dir}")
                    },
                });
            }
        }
    }
    out.sort_by_key(|p| std::cmp::Reverse(p.prefix.len()));
    out
}

/// Resolves `.` and `..` segments in a slash-separated path.
pub fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    // `//server/share` keeps both slashes.
    let root = match path {
        p if p.starts_with("//") => "//",
        p if p.starts_with('/') => "/",
        _ => "",
    };
    format!("{root}{}", parts.join("/"))
}

/// Parses `<module name="Vendor_Module"/>` from a module.xml.
pub fn parse_module_name(xml: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e)) => {
                if e.name().as_ref().eq_ignore_ascii_case("module") {
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == "name"
                            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        {
                            let v = v.trim().to_owned();
                            if !v.is_empty() {
                                return Some(v);
                            }
                        }
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

/// Position of an enabled module in `app/etc/config.php`; `None` for a disabled
/// or unlisted one. A later module overrides an earlier one.
pub fn load_rank(config: &str, module: &str) -> Option<usize> {
    let at = config.find(&format!("'{module}' =>"))?;
    let value = config[at..].split_once("=>")?.1.trim_start();
    value.starts_with('1').then_some(at + 1)
}

/// Class FQN from a file path, using the index (PSR-4 reverse lookup + app/code).
pub fn fqn_of_path(index: &ModuleIndex, root: &str, path: &str) -> Option<String> {
    let root = root.trim_end_matches(['/', '\\']);
    let rel = path
        .strip_prefix(root)
        .map(|r| r.trim_start_matches(['/', '\\']));
    if let Some(rel) = rel
        && let Some(rest) = rel.strip_prefix("app/code/")
        && rest.ends_with(".php")
    {
        let parts: Vec<&str> = rest.trim_end_matches(".php").split('/').collect();
        if parts.len() >= 3 {
            return Some(format!(
                "{}\\{}\\{}",
                parts[0],
                parts[1],
                parts[2..].join("\\")
            ));
        }
    }
    let path = path.trim_end_matches(['/', '\\']);
    // The deepest base directory owning the file wins.
    index
        .psr4
        .iter()
        .filter_map(|psr| {
            let base = psr.base.trim_end_matches(['/', '\\']);
            let rest = path.strip_prefix(base)?.strip_prefix('/')?;
            let class = rest.strip_suffix(".php")?.replace('/', "\\");
            Some((base.len(), format!("{}{class}", psr.prefix)))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, fqn)| fqn)
}

/// `execute` → `BeforeExecute` (the plugin method suffix for a prefix).
pub fn plugin_method_name(prefix: &str, target_method: &str) -> String {
    let mut chars = target_method.chars();
    let capitalized: String = match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    };
    format!("{prefix}{capitalized}")
}

/// Splits `beforeExecute` into the plugin prefix and the target method, when it has one.
pub fn split_plugin_method(method: &str) -> Option<(&'static str, String)> {
    for prefix in ["before", "around", "after"] {
        if let Some(rest) = method.strip_prefix(prefix)
            && !rest.is_empty()
            && rest.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        {
            let mut chars = rest.chars();
            let lowered: String = chars.next()?.to_lowercase().chain(chars).collect();
            return Some((prefix, lowered));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_namespace_maps_underscore() {
        assert_eq!(module_namespace("Acme_Shop").as_deref(), Some("Acme\\Shop"));
        assert_eq!(module_namespace("Acme"), None);
    }

    #[test]
    fn class_candidates_prefers_app_code() {
        let index = ModuleIndex {
            modules: vec![Module {
                name: "Acme_Shop".into(),
                dir: "app/code/Acme/Shop".into(),
            }],
            psr4: vec![Psr4 {
                prefix: "Acme\\Shop\\".into(),
                base: "/p/vendor/acme/shop".into(),
            }],
            ..Default::default()
        };
        let candidates = class_candidates(&index, "Acme\\Shop\\Plugin\\Badge");
        assert_eq!(candidates[0], "app/code/Acme/Shop/Plugin/Badge.php");
        assert_eq!(candidates[1], "/p/vendor/acme/shop/Plugin/Badge.php");
    }

    #[test]
    fn di_parsing_collects_preferences_and_plugins_with_lines() {
        let xml = "<?xml version=\"1.0\"?>\n<config>\n  <preference for=\"Magento\\Catalog\\Model\\Product\" type=\"Acme\\Shop\\Model\\Product\"/>\n  <type name=\"Magento\\Catalog\\Model\\Product\">\n    <plugin name=\"acme.badge\" type=\"Acme\\Shop\\Plugin\\Badge\" sortOrder=\"10\"/>\n    <plugin name=\"acme.off\" type=\"Acme\\Shop\\Plugin\\Off\" disabled=\"true\"/>\n  </type>\n</config>";
        let (preferences, plugins) = parse_di(xml);
        assert_eq!(preferences.len(), 1);
        assert_eq!(preferences[0].line, 2);
        assert_eq!(preferences[0].to, "Acme\\Shop\\Model\\Product");
        assert_eq!(plugins.len(), 2);
        assert_eq!(plugins[0].plugin, "Acme\\Shop\\Plugin\\Badge");
        assert_eq!(plugins[0].sort_order, 10);
        assert_eq!(plugins[0].target_line, 3);
        assert!(plugins[1].disabled);
    }

    #[test]
    fn installed_json_psr4() {
        let json = r#"{"packages":[
            {"name":"acme/shop","autoload":{"psr-4":{"Acme\\Shop\\":"src/"}}},
            {"name":"vendor/lib","install-path":"../other/dir","autoload":{"psr-4":{"Vendor\\Lib\\":["a","b/"]}}}
        ]}"#;
        let psr4 = parse_installed_json(json, "/srv/magento");
        let bases: Vec<&str> = psr4.iter().map(|p| p.base.as_str()).collect();
        assert_eq!(
            bases,
            [
                "/srv/magento/vendor/other/dir/a",
                "/srv/magento/vendor/other/dir/b",
                "/srv/magento/vendor/acme/shop/src",
            ]
        );
        let index = ModuleIndex {
            psr4,
            ..Default::default()
        };
        assert_eq!(
            fqn_of_path(
                &index,
                "/srv/magento",
                "/srv/magento/vendor/acme/shop/src/A/B.php"
            )
            .as_deref(),
            Some("Acme\\Shop\\A\\B")
        );
    }

    #[test]
    fn module_name_parsing() {
        assert_eq!(
            parse_module_name(r#"<config><module name="Acme_Shop"/></config>"#).as_deref(),
            Some("Acme_Shop")
        );
    }

    #[test]
    fn plugin_method_names_round_trip() {
        assert_eq!(plugin_method_name("before", "execute"), "beforeExecute");
        assert_eq!(
            split_plugin_method("afterExecute"),
            Some(("after", "execute".into()))
        );
        assert_eq!(split_plugin_method("execute"), None);
        assert_eq!(split_plugin_method("afterward"), None);
    }

    #[test]
    fn fqn_of_path_app_code() {
        let index = ModuleIndex::default();
        assert_eq!(
            fqn_of_path(&index, "/p", "/p/app/code/Acme/Shop/Plugin/Badge.php").as_deref(),
            Some("Acme\\Shop\\Plugin\\Badge")
        );
    }
}
