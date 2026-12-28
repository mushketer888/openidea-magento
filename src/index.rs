//! Project model: Magento detection, module index, di.xml scanning, caching.

use crate::model::{self, DiFile, Dispatch, Module, ModuleIndex, Usages};
use crate::text;
use openidea_plugin::{NotificationLevel, TextQuery, host};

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

/// Storage is per plugin, not per project: each project gets its own keys.
fn key(name: &str, root: &str) -> String {
    format!("{name}:{root}")
}

/// Stores `json`; when the 64 MiB quota is full, other projects' indexes make
/// room (they are rebuilt when those projects are opened again).
fn save(name: &str, root: &str, json: &str) {
    // Keys of 0.1.x, shared by all projects.
    let _ = host::storage::delete(name);
    let key = key(name, root);
    if host::storage::set(&key, json).is_ok() {
        return;
    }
    evict(root);
    let (level, message) = match host::storage::set(&key, json) {
        Ok(()) => (
            NotificationLevel::Info,
            "Index storage was full (64 MiB): indexes of other projects were removed. They are rebuilt when you open those projects.".to_owned(),
        ),
        Err(error) => (
            NotificationLevel::Warning,
            format!("Could not store the index, so navigation will be incomplete: {error}"),
        ),
    };
    host::notify(level, "Magento", &message);
}

/// Deletes every stored index that is not of the project at `root`.
fn evict(root: &str) {
    let own = [key(STORAGE_KEY, root), key(USAGES_KEY, root)];
    for stored in host::storage::keys("magento.").unwrap_or_default() {
        if !own.contains(&stored) {
            let _ = host::storage::delete(&stored);
        }
    }
}

/// A line in the IDE's log, to see what was indexed without opening the storage.
fn log(message: &str) {
    host::log(openidea_plugin::LogLevel::Info, message);
}

/// The stored class usages of the project at `root`, if they were built.
pub fn usages(root: &str) -> Option<Usages> {
    let json = host::storage::get(&key(USAGES_KEY, root)).ok().flatten()?;
    serde_json::from_str::<Usages>(&json)
        .ok()
        .filter(|u| u.root == root && u.format == model::FORMAT)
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
    let task = host::begin_task("Indexing Magento", true);
    let vendor = host::setting_bool("includeVendor") != Some(false);
    let mut files = Vec::new();
    for (own, packages) in USAGE_GLOBS {
        for glob in std::iter::once(own).chain(vendor.then_some(packages)) {
            files.extend(project.find_files(glob, FILE_LIMIT).unwrap_or_default());
        }
    }
    let mut usages = Usages {
        format: model::FORMAT,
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
    usages.partial = !collect_dispatches(&mut usages, project, vendor);
    task.report(files.len() as u32, None, Some("plugin targets"));
    collect_heirs(&mut usages, project, index);
    // An incomplete one must not replace what is stored.
    if !usages.partial
        && let Ok(json) = serde_json::to_string(&usages)
    {
        save(USAGES_KEY, root, &json);
    }
    log(&format!(
        "usages of {root}: {} files, {} classes, {} events",
        files.len(),
        usages.classes.len(),
        usages.events.len()
    ));
    Some(usages)
}

/// How many of the files the indexes are built from the IDE finds by now.
pub fn count_files(project: &host::Project) -> usize {
    // While the IDE indexes, one search can take most of an event's 5 s.
    let _task = host::begin_task("Indexing Magento", false);
    let vendor = host::setting_bool("includeVendor") != Some(false);
    let usages = USAGE_GLOBS
        .iter()
        .flat_map(|(own, packages)| std::iter::once(*own).chain(vendor.then_some(*packages)));
    [MODULE_GLOB, DI_GLOB]
        .into_iter()
        .chain(usages)
        .map(|glob| {
            project
                .find_files(glob, FILE_LIMIT)
                .unwrap_or_default()
                .len()
        })
        .sum()
}

/// Reads again the changed XML files, instead of everything `build_usages` does.
pub fn update_usages(
    project: &host::Project,
    index: &ModuleIndex,
    usages: &mut Usages,
    changed: &[&String],
) {
    let relevant: Vec<_> = changed
        .iter()
        .filter(|p| !p.ends_with("/module.xml") && !p.ends_with(".php"))
        .collect();
    if relevant.is_empty() {
        return;
    }
    // An open task raises the call budget from 5 s to 60 s.
    let _task = host::begin_task("Indexing Magento", false);
    for path in relevant {
        usages.forget(path);
        let Ok(xml) = project.read_file(path) else {
            continue;
        };
        model::collect_usages(usages, path, &xml);
        if !path.ends_with("/di.xml") {
            continue;
        }
        let (_, plugins) = model::parse_di(&xml);
        // Heirs are only added: a stale one matches no declared plugin.
        for plugin in &plugins {
            let target = &plugin.target;
            let Some((_, text)) = read_class(index, project, target) else {
                continue;
            };
            for (ancestor, _, _) in ancestors(index, project, &text) {
                let heirs = usages.heirs.entry(ancestor).or_default();
                if !heirs.contains(target) {
                    heirs.push(target.clone());
                }
            }
        }
    }
    if let Ok(json) = serde_json::to_string(usages) {
        save(USAGES_KEY, &index.root, &json);
    }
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
    stored(root).or_else(|| Some(reload(project, root)))
}

/// The stored index of the project at `root`. All a provider may call: a scan
/// does not fit its 500 ms budget while the IDE is busy.
pub fn stored(root: &str) -> Option<ModuleIndex> {
    let json = host::storage::get(&key(STORAGE_KEY, root)).ok().flatten()?;
    serde_json::from_str::<ModuleIndex>(&json)
        .ok()
        .filter(|index| index.root == root && index.format == model::FORMAT)
}

/// Forces a rebuild and stores it.
pub fn reload(project: &host::Project, root: &str) -> ModuleIndex {
    let index = build(project, root);
    log(&format!(
        "index of {root}: {} modules, {} di.xml, {} namespaces",
        index.modules.len(),
        index.di.len(),
        index.psr4.len()
    ));
    // An empty index is not cached: the project may not be installed yet.
    let empty = index.modules.is_empty() && index.psr4.is_empty() && index.di.is_empty();
    let json = if empty {
        None
    } else {
        serde_json::to_string(&index).ok()
    };
    match json {
        Some(json) => save(STORAGE_KEY, root, &json),
        None => {
            let _ = host::storage::delete(&key(STORAGE_KEY, root));
        }
    }
    index
}

fn build(project: &host::Project, root: &str) -> ModuleIndex {
    let mut index = ModuleIndex {
        format: model::FORMAT,
        root: root.to_owned(),
        ..Default::default()
    };
    // Not a Magento root: an empty index.
    if !model::is_magento_root(|rel| project.exists(rel).unwrap_or(false)) {
        return index;
    }
    // While the IDE indexes, the searches alone can outlast an event's 5 s.
    let _task = host::begin_task("Indexing Magento", false);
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

    let mut di = project.find_files(DI_GLOB, FILE_LIMIT).unwrap_or_default();
    // Magento's own preferences, outside any module.
    di.extend(
        project
            .find_files("app/etc/**/di.xml", FILE_LIMIT)
            .unwrap_or_default(),
    );
    for path in di {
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
fn collect_dispatches(usages: &mut Usages, project: &host::Project, vendor: bool) -> bool {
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
            return false;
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
    true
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
    fn each_project_keeps_its_own_index() {
        let mock = mock();
        let project = mock.invocation().project().unwrap();
        host::storage::set("magento.index", "old shared key").unwrap();
        reload(&project, "/project");
        save(STORAGE_KEY, "/other", "{}");
        assert_eq!(
            host::storage::keys("magento.").unwrap(),
            ["magento.index:/other", "magento.index:/project"]
        );
        assert!(stored("/project").is_some());
        evict("/project");
        assert_eq!(
            host::storage::keys("magento.").unwrap(),
            ["magento.index:/project"]
        );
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
        assert!(host::storage::keys("magento.").unwrap().is_empty());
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
