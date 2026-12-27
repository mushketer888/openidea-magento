//! Project model: Magento detection, module index, di.xml scanning, caching.

use crate::model::{self, DiFile, Dispatch, Module, ModuleIndex, Usages};
use crate::text;
use openidea_plugin::{TextQuery, host};

const STORAGE_KEY: &str = "magento.index";
/// Scanned di.xml files under `app/code` (the reverse gutter source).
pub const DI_GLOB: &str = "app/code/**/etc/**/di.xml";
pub const MODULE_GLOB: &str = "app/code/*/*/etc/module.xml";
const FILE_LIMIT: u32 = 4000;
const USAGES_KEY: &str = "magento.usages";
/// XML that names classes or events: (project's own, Composer packages').
const USAGE_GLOBS: [(&str, &str); 5] = [
    ("app/**/layout/*.xml", "vendor/**/layout/*.xml"),
    ("app/**/etc/**/di.xml", "vendor/**/etc/**/di.xml"),
    ("app/**/etc/**/events.xml", "vendor/**/etc/**/events.xml"),
    ("app/**/etc/**/webapi.xml", "vendor/**/etc/**/webapi.xml"),
    ("app/**/page_layout/*.xml", "vendor/**/page_layout/*.xml"),
];

/// The stored class usages of the project at `root`, if they were built.
pub fn usages(root: &str) -> Option<Usages> {
    let json = host::storage::get(USAGES_KEY).ok().flatten()?;
    serde_json::from_str::<Usages>(&json)
        .ok()
        .filter(|u| u.root == root)
}

/// Reads the layout, di.xml, events.xml and webapi.xml files and finds the event
/// dispatches. Far too slow for a provider call: run it
/// from a command or an event. `None` outside a Magento root or when cancelled.
pub fn build_usages(project: &host::Project, index: &ModuleIndex) -> Option<Usages> {
    let root = index.root.as_str();
    if !model::is_magento_root(|rel| project.exists(rel).unwrap_or(false)) {
        return None;
    }
    // An open task raises the call budget from 5 s to 60 s.
    let task = host::begin_task("Magento: indexing XML", true);
    let vendor = host::setting_bool("includeVendor") != Some(false);
    let mut files = Vec::new();
    for (own, packages) in USAGE_GLOBS {
        for glob in std::iter::once(own).chain(vendor.then_some(packages)) {
            files.extend(project.find_files(glob, FILE_LIMIT).unwrap_or_default());
        }
    }
    let mut usages = Usages {
        root: root.to_owned(),
        ..Default::default()
    };
    for (done, path) in files.iter().enumerate() {
        if done % 50 == 0 {
            if task.is_cancelled() {
                return None;
            }
            task.report(done as u32, Some(files.len() as u32), None);
        }
        if let Ok(xml) = project.read_file(path) {
            model::collect_usages(&mut usages, path, &xml);
            // `app/` di.xml is already in the module index.
            if path.contains("/vendor/") && path.ends_with("/di.xml") {
                let (preferences, plugins) = model::parse_di(&xml);
                if !preferences.is_empty() || !plugins.is_empty() {
                    usages.di.push(DiFile {
                        path: path.clone(),
                        preferences,
                        plugins,
                    });
                }
            }
        }
    }
    task.report(files.len() as u32, None, Some("event dispatches"));
    collect_dispatches(&mut usages, project, vendor);
    task.report(files.len() as u32, None, Some("plugin targets"));
    collect_heirs(&mut usages, project, index);
    if let Ok(json) = serde_json::to_string(&usages) {
        let _ = host::storage::set(USAGES_KEY, &json);
    }
    Some(usages)
}

/// Source of the class `fqn`: its path and text.
pub fn read_class(
    index: &ModuleIndex,
    project: &host::Project,
    fqn: &str,
) -> Option<(String, String)> {
    model::class_candidates(index, fqn)
        .into_iter()
        .find_map(|path| {
            let text = project.read_file(&path).ok()?;
            Some((path, text))
        })
}

/// Parent classes and interfaces of `text`, nearest first, with their sources.
// ponytail: stops after 20 types.
pub fn ancestors(
    index: &ModuleIndex,
    project: &host::Project,
    text: &str,
) -> Vec<(String, String, String)> {
    let mut queue = text::php_parents(text);
    let mut found = Vec::new();
    let mut next = 0;
    while next < queue.len() && next < 20 {
        let fqn = queue[next].clone();
        next += 1;
        let Some((path, text)) = read_class(index, project, &fqn) else {
            continue;
        };
        for parent in text::php_parents(&text) {
            if !queue.contains(&parent) {
                queue.push(parent);
            }
        }
        found.push((fqn, path, text));
    }
    found
}

/// Which classes each plugin target inherits from, so a parent's file can show
/// the plugins of its children.
fn collect_heirs(usages: &mut Usages, project: &host::Project, index: &ModuleIndex) {
    let targets: std::collections::BTreeSet<String> = index
        .di
        .iter()
        .chain(&usages.di)
        .flat_map(|file| file.plugins.iter().map(|p| p.target.clone()))
        .collect();
    for target in targets {
        let Some((_, text)) = read_class(index, project, &target) else {
            continue;
        };
        for (ancestor, _, _) in ancestors(index, project, &text) {
            usages
                .heirs
                .entry(ancestor)
                .or_default()
                .push(target.clone());
        }
    }
}

/// The project index: from storage when it is current, else a fresh scan (stored for later calls).
pub fn cached(project: &host::Project, root: &str) -> Option<ModuleIndex> {
    if let Some(json) = host::storage::get(STORAGE_KEY).ok().flatten()
        && let Ok(index) = serde_json::from_str::<ModuleIndex>(&json)
        && index.root == root
    {
        return Some(index);
    }
    Some(reload(project, root))
}

/// Forces a rebuild and stores it.
pub fn reload(project: &host::Project, root: &str) -> ModuleIndex {
    let index = build(project, root);
    // An empty index is not cached: the project may not be installed yet.
    let empty = index.modules.is_empty() && index.psr4.is_empty() && index.di.is_empty();
    let json = if empty { None } else { serde_json::to_string(&index).ok() };
    let _ = match json {
        Some(json) => host::storage::set(STORAGE_KEY, &json),
        None => host::storage::delete(STORAGE_KEY),
    };
    index
}

fn build(project: &host::Project, root: &str) -> ModuleIndex {
    let mut index = ModuleIndex {
        root: root.to_owned(),
        ..Default::default()
    };
    // Not a Magento root: an empty index.
    if !model::is_magento_root(|rel| project.exists(rel).unwrap_or(false)) {
        return index;
    }
    for path in project
        .find_files(MODULE_GLOB, FILE_LIMIT)
        .unwrap_or_default()
    {
        let Some(dir) = path.strip_suffix("/etc/module.xml").map(str::to_owned) else {
            continue;
        };
        let name = project
            .read_file(&path)
            .ok()
            .and_then(|xml| model::parse_module_name(&xml))
            .or_else(|| dir.rsplit('/').next().map(str::to_owned));
        if let Some(name) = name {
            index.modules.push(Module { name, dir });
        }
    }
    index.modules.sort_by(|a, b| a.name.cmp(&b.name));

    if host::setting_bool("includeVendor") != Some(false)
        && let Ok(json) = project.read_file("vendor/composer/installed.json")
    {
        index.psr4 = model::parse_installed_json(&json, root);
    }

    for path in project.find_files(DI_GLOB, FILE_LIMIT).unwrap_or_default() {
        let Ok(xml) = project.read_file(&path) else {
            continue;
        };
        let (preferences, plugins) = model::parse_di(&xml);
        if !preferences.is_empty() || !plugins.is_empty() {
            index.di.push(DiFile {
                path,
                preferences,
                plugins,
            });
        }
    }
    index
}

/// One search for every `dispatch(` call. It takes seconds with `vendor/`, so
/// the click in events.xml only looks the result up.
fn collect_dispatches(usages: &mut Usages, project: &host::Project, vendor: bool) {
    let query = TextQuery {
        pattern: "dispatch(".into(),
        regex: false,
        case_sensitive: true,
        whole_word: false,
        include: vec!["**/*.php".into()],
        exclude: if vendor {
            Vec::new()
        } else {
            vec!["vendor/**".into()]
        },
    };
    let found = match project.search_text(&query, 10_000) {
        Ok(found) => found,
        Err(error) => {
            host::log(
                openidea_plugin::LogLevel::Warn,
                &format!("event dispatch search failed: {error}"),
            );
            return;
        }
    };
    for hit in found.matches {
        let line = hit.location.range.start.line;
        let mut name = model::dispatched_event(&hit.line).map(str::to_owned);
        // The name is often on the line after `dispatch(`.
        if name.is_none()
            && hit.line.trim_end().ends_with("dispatch(")
            && let Ok(php) = project.read_file(&hit.location.path)
        {
            let from = text::line_start(&php, line);
            name = model::dispatched_event(&php[from..]).map(str::to_owned);
        }
        if let Some(name) = name {
            usages.events.entry(name).or_default().push(Dispatch {
                path: hit.location.path,
                line,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn mock() -> MockHost {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_dir("vendor/magento/framework");
        mock.add_file("vendor/magento/framework/registration.php", "<?php");
        mock.add_file(
            "app/code/Acme/Shop/etc/module.xml",
            r#"<config><module name="Acme_Shop"/></config>"#,
        );
        mock.add_file(
            "app/code/Acme/Shop/etc/di.xml",
            "<?xml version=\"1.0\"?>\n<config>\n  <preference for=\"Magento\\Catalog\\Model\\Product\" type=\"Acme\\Shop\\Model\\Product\"/>\n</config>\n",
        );
        mock.add_file(
            "vendor/composer/installed.json",
            r#"{"packages":[{"name":"magento/framework","autoload":{"psr-4":{"Magento\\Framework\\":""}}}]}"#,
        );
        mock
    }

    #[test]
    fn detection_gates_the_index() {
        let plain = MockHost::install().with_capabilities(&["project.read", "storage"]);
        plain.add_file(
            "app/code/Acme/Shop/etc/module.xml",
            r#"<config><module name="Acme_Shop"/></config>"#,
        );
        let project = plain.invocation().project().unwrap();
        let index = build(&project, "/project");
        assert!(
            index.modules.is_empty(),
            "a folder without the framework is not a Magento root"
        );
    }

    #[test]
    fn detection_and_index_build() {
        let mock = mock();
        let project = mock.invocation().project().unwrap();
        let index = build(&project, "/project");
        assert_eq!(index.modules.len(), 1);
        assert_eq!(index.modules[0].name, "Acme_Shop");
        assert_eq!(index.di.len(), 1);
        assert_eq!(index.di[0].preferences.len(), 1);
        assert!(
            index
                .psr4
                .iter()
                .any(|p| p.prefix == "Magento\\Framework\\")
        );
    }

    #[test]
    fn area_di_xml_is_indexed() {
        let mock = mock();
        mock.add_file(
            "app/code/Acme/Shop/etc/frontend/di.xml",
            r#"<config><preference for="A\B" type="C\D"/></config>"#,
        );
        let project = mock.invocation().project().unwrap();
        assert_eq!(build(&project, "/project").di.len(), 2);
    }

    #[test]
    fn empty_index_is_not_cached() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        let project = mock.invocation().project().unwrap();
        cached(&project, "/project").unwrap();
        assert!(host::storage::get(STORAGE_KEY).unwrap().is_none());
    }

    #[test]
    fn cache_round_trips_through_storage() {
        let mock = mock();
        let ctx = mock.invocation();
        let project = ctx.project().unwrap();
        let first = cached(&project, "/project").unwrap();
        let second = cached(&project, "/project").unwrap();
        assert_eq!(first.modules, second.modules);
        assert_eq!(first.di.len(), second.di.len());
    }
}
