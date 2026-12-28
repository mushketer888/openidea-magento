//! Magento 2 for OpenIDEA: project detection, module index, and
//! click-to-navigate between PHP classes and di.xml.

mod check;
mod index;
mod model;
mod nav;
mod text;

use openidea_plugin::diagnostics::DiagnosticsProvider;
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, LineMarker, Providers};
use openidea_plugin::{
    Context, Error, Event, EventKind, Invocation, Plugin, SubscriptionOptions, host,
    register_plugin,
};
use openidea_plugin::{Diagnostic, Location, Position, Range};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

/// Start of the id of the timer that rebuilds a project's stored index.
const RESCAN: &str = "rescan:";
/// The IDE answers `find_files` from its own index, partial while it is still
/// being built, and says nothing when it is done: the number of files found is
/// asked for this often until it stops growing.
const CHECK_MS: u32 = 15_000;
/// Checks after which the index is built whatever the number does.
const MAX_CHECKS: u32 = 40;

#[derive(Default)]
pub struct MagentoPlugin {
    /// In-memory copy of the stored usages, so providers do not parse them again.
    usages: Option<model::Usages>,
    /// The stored module index, parsed once until the next event.
    index: Option<Rc<model::ModuleIndex>>,
    /// The root whose indexing was cancelled: not started again by itself.
    cancelled: Option<String>,
    /// Roots whose index was, or is due to be, built again since the IDE started.
    checked: HashSet<String>,
    /// Files found at the last check of a root, and the checks made.
    found: HashMap<String, (usize, u32)>,
    /// Markers by document path, with the text they were computed from.
    markers: HashMap<String, (String, Vec<LineMarker>)>,
}

impl Plugin for MagentoPlugin {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        // Scanning is too slow for a provider call, so the module index and the
        // XML usages are built on editor events and stored for later calls.
        host::subscribe(EventKind::FileOpened)?;
        host::subscribe(EventKind::EditorFocused)?;
        host::subscribe(EventKind::FileSaved)?;
        // What the index and the usages are built from, however it was changed.
        host::subscribe_paths_with_options(
            "files-changed",
            &SubscriptionOptions::new([
                "app/**/di.xml",
                "app/**/module.xml",
                "app/etc/config.php",
                "app/**/events.xml",
                "app/**/webapi.xml",
                "app/**/layout/*.xml",
                "app/**/page_layout/*.xml",
            ])
            .with_debounce_ms(500),
        )?;
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let Some(project) = ctx.project() else {
            return;
        };
        let Ok(root) = project.root() else {
            return;
        };
        // Markers read other files, so any save can make them stale.
        if events.iter().any(|e| matches!(e, Event::FileSaved(_))) {
            self.markers.clear();
        }
        let paths: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                Event::FilesChanged(f) => Some(f),
                _ => None,
            })
            .flat_map(|f| f.created.iter().chain(&f.modified).chain(&f.removed))
            .collect();
        let changed = events.iter().any(|e| matches!(e, Event::FilesChanged(_)));
        // Providers only read what is built here.
        let rebuild = paths.iter().any(|p| {
            ["/di.xml", "/module.xml", "/config.php"]
                .iter()
                .any(|name| p.ends_with(name))
        });
        let due = events
            .iter()
            .any(|e| matches!(e, Event::Timer(id) if id.starts_with(RESCAN)));
        let rescan = due && self.settled(&project, &root);
        let index = if rebuild || rescan {
            Some(index::reload(&project, &root))
        } else {
            index::cached(&project, &root)
        };
        self.index = None;
        let Some(index) = index else {
            return;
        };
        let mut loaded = false;
        if self.usages.as_ref().is_none_or(|u| u.root != root)
            && self.cancelled.as_ref() != Some(&root)
        {
            self.usages = index::usages(&root).or_else(|| index::build_usages(&project, &index));
            loaded = self.usages.is_some();
            // Nothing in a Magento root: the task was cancelled.
            if !loaded && model::is_magento_root(|rel| project.exists(rel).unwrap_or(false)) {
                self.cancelled = Some(root.clone());
            }
        }
        if rescan {
            // Cancelled: the stored one stays.
            if let Some(fresh) = index::build_usages(&project, &index) {
                self.usages = Some(fresh);
                loaded = true;
            }
        } else if let Some(usages) = self.usages.as_mut().filter(|u| u.root == root) {
            index::update_usages(&project, &index, usages, &paths);
        }
        // Built without the events: build again the next time the project is seen.
        if self.usages.as_ref().is_some_and(|u| u.partial) {
            self.checked.remove(&root);
        }
        // What was stored, or has just been built while the IDE was still
        // indexing, may be incomplete: build once more when that is over.
        if !due
            && self.usages.as_ref().is_some_and(|u| u.root == root)
            && self.checked.insert(root.clone())
        {
            schedule_check(&root);
        }
        // The IDE keeps a tab's markers until told they are stale.
        if loaded || changed {
            self.markers.clear();
            let _ = project.refresh_line_markers(None);
        }
        // Warnings are only asked for on open and edit: publish them again for
        // a tab shown after the plugin reloaded or an index changed.
        for event in events {
            let (Event::FileOpened(path) | Event::EditorFocused(Some(path))) = event else {
                continue;
            };
            if !path.ends_with(".xml") {
                continue;
            }
            let Ok(text) = project.read_file(path) else {
                continue;
            };
            self.diagnostics(&Document {
                path: path.clone(),
                language: "xml".into(),
                version: 0,
                text,
            });
        }
        // The IDE skips a marker request that waited over 50 ms for this call,
        // and does not repeat it by itself.
        if self.usages.as_ref().is_some_and(|u| u.root == root) {
            for event in events {
                if let Event::FileOpened(path) | Event::EditorFocused(Some(path)) = event
                    && path.ends_with(".php")
                {
                    refresh_markers(&project, path);
                }
            }
        }
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "reload-index" => {
                let project = ctx
                    .project()
                    .ok_or_else(|| Error::Failed("open a Magento project first".into()))?;
                let root = project.root()?;
                let index = index::reload(&project, &root);
                self.index = None;
                self.reindexed(index::build_usages(&project, &index), &root);
                self.markers.clear();
                let _ = project.refresh_line_markers(None);
                let mut report = format!(
                    "Magento index: {} modules, {} di.xml files, {} classes used in XML, {} events",
                    index.modules.len(),
                    index.di.len(),
                    self.usages.as_ref().map_or(0, |u| u.classes.len()),
                    self.usages.as_ref().map_or(0, |u| u.events.len())
                );
                // The IDE lists no git-ignored files to plugins.
                let vendor_hidden = host::setting_bool("includeVendor") != Some(false)
                    && project.exists("vendor").unwrap_or(false)
                    && self.usages.as_ref().is_some_and(|u| {
                        !u.classes
                            .values()
                            .flatten()
                            .any(|usage| usage.path.contains("/vendor/"))
                    });
                if vendor_hidden {
                    report.push_str(
                        ". vendor/ is git-ignored, so its XML is not indexed: add `!/vendor/*` to a .ignore file in the project root",
                    );
                }
                host::notify(openidea_plugin::NotificationLevel::Info, "Magento", &report);
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }
}

impl Providers for MagentoPlugin {
    /// Event names inside `<event name="…">` of an events.xml.
    fn completion(
        &mut self,
        doc: &Document,
        at: Position,
        _trigger: Option<&str>,
    ) -> Vec<CompletionItem> {
        let methods = self.method_completion(doc, at);
        if !methods.is_empty() || !doc.path.ends_with("/events.xml") {
            return methods;
        }
        let before = &doc.text[..text::offset_of(&doc.text, at.line, at.character)];
        let tag = &before[before.rfind('<').unwrap_or(0)..];
        let Some(typed) = tag
            .starts_with("<event ")
            .then(|| tag.rsplit_once("name=\""))
            .flatten()
            .map(|(_, typed)| typed)
            .filter(|typed| !typed.contains('"'))
        else {
            return Vec::new();
        };
        let start = Position::new(at.line, at.character.saturating_sub(typed.len() as u32));
        let Some(root) = self.index(doc).map(|i| i.root.clone()) else {
            return Vec::new();
        };
        let Some(usages) = self.usages(&root) else {
            return Vec::new();
        };
        let names: std::collections::BTreeSet<&String> = usages
            .events
            .keys()
            .chain(usages.observers.keys())
            .collect();
        names
            .into_iter()
            .map(|name| {
                let mut item = CompletionItem::new(name, CompletionKind::Value);
                item.replace = Some(Range::new(start, at));
                item.detail = usages
                    .events
                    .get(name)
                    .map(|calls| format!("dispatched in {} places", calls.len()));
                item
            })
            .collect()
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        let Some(index) = self.index(doc) else {
            return Vec::new();
        };
        let usages = self.usages(&index.root);
        match doc.language.as_str() {
            "xml" => nav::xml_definition(&index, usages, doc, at),
            "php" => nav::php_definition(&index, usages, doc, at),
            _ => Vec::new(),
        }
    }

    fn line_markers(&mut self, doc: &Document) -> Vec<LineMarker> {
        let setting = match doc.language.as_str() {
            "xml" => "markerXml",
            "php" => "markerPhp",
            _ => return Vec::new(),
        };
        if host::setting_bool(setting) == Some(false) {
            return Vec::new();
        }
        if let Some((text, markers)) = self.markers.get(&doc.path)
            && *text == doc.text
        {
            return markers.clone();
        }
        let Some(index) = self.index(doc) else {
            return Vec::new();
        };
        let markers = match doc.language.as_str() {
            "xml" => nav::xml_markers(&index, doc),
            _ => nav::php_markers(&index, self.usages(&index.root), doc),
        };
        self.markers
            .insert(doc.path.clone(), (doc.text.clone(), markers.clone()));
        // The IDE silently drops an answer that takes over 50 ms. Asked again, it
        // gets this one from the cache, which asks for nothing more.
        if let Some(project) = host::project_of(&doc.path) {
            refresh_markers(&project, &doc.path);
        }
        markers
    }
}

fn schedule_check(root: &str) {
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    let id = format!("{RESCAN}{:x}", hasher.finish());
    if let Err(error) = host::schedule(&id, CHECK_MS) {
        host::log(
            openidea_plugin::LogLevel::Warn,
            &format!("scheduling the index rebuild failed: {error}"),
        );
    }
}

/// Has the IDE ask for the markers of the file at the absolute `path` again.
fn refresh_markers(project: &host::Project, path: &str) {
    // The host only takes a path relative to the project.
    let relative = project
        .root()
        .ok()
        .and_then(|root| Some(path.strip_prefix(&root)?.trim_start_matches('/').to_owned()));
    if let Some(relative) = relative
        && let Err(error) = project.refresh_line_markers(Some(&relative))
    {
        host::log(
            openidea_plugin::LogLevel::Warn,
            &format!("refreshing the markers of {relative} failed: {error}"),
        );
    }
}

impl DiagnosticsProvider for MagentoPlugin {
    fn diagnostics(&mut self, doc: &Document) -> Vec<Diagnostic> {
        // The IDE silently drops an answer that takes over 50 ms; what is
        // published stays, so nothing is returned as well.
        let found = self.inspect(doc);
        let _ = host::publish_diagnostics(&doc.path, &found);
        // Checking an XML file may take long enough to have its markers skipped.
        if doc.path.ends_with(".xml")
            && self.usages.is_some()
            && let Some(project) = host::project_of(&doc.path)
        {
            refresh_markers(&project, &doc.path);
        }
        Vec::new()
    }
}

impl MagentoPlugin {
    fn inspect(&mut self, doc: &Document) -> Vec<Diagnostic> {
        let mut found = check::uncacheable(doc);
        found.extend(check::module_name(doc));
        if doc.path.ends_with(".xml")
            && let Some(project) = host::project_of(&doc.path)
            && let Some(index) = self.index(doc)
            && let Some(usages) = self.usages(&index.root)
        {
            found.extend(check::unknown_classes(&project, &index, usages, doc));
            found.extend(check::plugin_names(&project, &index, usages, doc));
            found.extend(check::observer_names(usages, doc));
            found.extend(check::preference_conflicts(&project, &index, usages, doc));
        }
        found
    }
}

impl MagentoPlugin {
    /// Takes the result of the Reload command; none means it was cancelled.
    fn reindexed(&mut self, usages: Option<model::Usages>, root: &str) {
        self.cancelled = usages.is_none().then(|| root.to_owned());
        self.usages = usages;
    }

    /// Whether the IDE finds as many files as at the last check; if not, checks
    /// again later.
    fn settled(&mut self, project: &host::Project, root: &str) -> bool {
        let files = index::count_files(project);
        let (last, checks) = self.found.get(root).copied().unwrap_or_default();
        if checks > 0 && (files == last || checks >= MAX_CHECKS) {
            self.found.remove(root);
            return true;
        }
        self.found.insert(root.to_owned(), (files, checks + 1));
        schedule_check(root);
        false
    }

    /// The usages of `root`, loaded from storage once.
    fn usages(&mut self, root: &str) -> Option<&model::Usages> {
        if self.usages.as_ref().is_none_or(|u| u.root != root) {
            self.usages = index::usages(root);
        }
        self.usages.as_ref()
    }

    /// The document's project index, once an event or the command built it.
    fn index(&mut self, doc: &Document) -> Option<Rc<model::ModuleIndex>> {
        let project = openidea_plugin::host::project_of(&doc.path)?;
        let root = project.root().ok()?;
        if self.index.as_ref().is_none_or(|i| i.root != root) {
            self.index = index::stored(&root).map(Rc::new);
        }
        self.index.clone()
    }
}

impl MagentoPlugin {
    /// `method="…"` of an element naming its class: the class's public methods.
    fn method_completion(&mut self, doc: &Document, at: Position) -> Vec<CompletionItem> {
        if doc.language != "xml" {
            return Vec::new();
        }
        let offset = text::offset_of(&doc.text, at.line, at.character);
        let Some(open) = doc.text[..offset].rfind('<') else {
            return Vec::new();
        };
        let close = doc.text[offset..]
            .find('>')
            .map_or(doc.text.len(), |i| offset + i);
        let Some(typed) = doc.text[open..offset]
            .rsplit_once("method=\"")
            .map(|(_, typed)| typed)
            .filter(|typed| !typed.contains('"'))
        else {
            return Vec::new();
        };
        let element = &doc.text[open..close];
        let Some(fqn) = ["class=\"", "instance=\""]
            .iter()
            .find_map(|key| element.split_once(key)?.1.split_once('"'))
            .map(|(fqn, _)| fqn.trim().trim_start_matches('\\'))
        else {
            return Vec::new();
        };
        let Some(index) = self.index(doc) else {
            return Vec::new();
        };
        let start = Position::new(at.line, at.character.saturating_sub(typed.len() as u32));
        nav::public_methods(&index, doc, fqn)
            .into_iter()
            .map(|(name, class)| {
                let mut item = CompletionItem::new(&name, CompletionKind::Method);
                item.replace = Some(Range::new(start, at));
                item.detail = Some(class);
                item
            })
            .collect()
    }
}

register_plugin!(MagentoPlugin, providers, diagnostics);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{Range, TextMatch, TextSearch};

    /// The plugin with the module index an editor event would have built.
    fn indexed(mock: &MockHost) -> MagentoPlugin {
        if let Some(project) = mock.invocation().project() {
            index::cached(&project, "/project");
        }
        MagentoPlugin::default()
    }

    #[test]
    fn providers_never_scan_and_events_build_the_missing_index() {
        let mock = workspace();
        let mut plugin = MagentoPlugin::default();
        let di = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", "<config/>");
        assert!(plugin.line_markers(&di).is_empty());
        assert!(plugin.inspect(&di).is_empty());
        assert!(index::stored("/project").is_none());

        // Usages left from before, the module index gone.
        plugin.handle_events(&[], &mock.invocation());
        host::storage::delete("magento.index:/project").unwrap();
        plugin.handle_events(&[], &mock.invocation());
        assert!(index::stored("/project").is_some());
    }

    fn workspace() -> MockHost {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage", "events"]);
        mock.add_dir("vendor/magento/framework");
        mock.add_file("vendor/magento/framework/registration.php", "<?php");
        mock.add_file(
            "app/code/Acme/Shop/etc/module.xml",
            r#"<config><module name="Acme_Shop"/></config>"#,
        );
        mock.add_file(
            "/project/app/code/Acme/Shop/Plugin/Price.php",
            "<?php\nnamespace Acme\\Shop\\Plugin;\nclass Price {\n    public function beforeExecute($subject) {}\n    public function afterExecute($subject, $result) {}\n}\n",
        );
        mock.add_file(
            "/project/app/code/Acme/Shop/Model/Product.php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n    public function execute() {}\n}\n",
        );
        mock.add_file(
            "app/code/Acme/Shop/etc/di.xml",
            "<?xml version=\"1.0\"?>\n<config>\n  <preference for=\"Magento\\Catalog\\Model\\Product\" type=\"Acme\\Shop\\Model\\Product\"/>\n  <type name=\"Magento\\Catalog\\Model\\Product\">\n    <plugin name=\"acme.price\" type=\"Acme\\Shop\\Plugin\\Price\" sortOrder=\"10\"/>\n  </type>\n</config>\n",
        );
        mock.add_file(
            "vendor/composer/installed.json",
            r#"{"packages":[{"name":"magento/framework","autoload":{"psr-4":{"Magento\\Framework\\":""}}}]}"#,
        );
        mock
    }

    fn document(path: &str, language: &str, text: &str) -> Document {
        Document {
            path: path.into(),
            language: language.into(),
            version: 1,
            text: text.into(),
        }
    }

    const DI: &str = "<?xml version=\"1.0\"?>\n<config>\n  <preference for=\"Magento\\Catalog\\Model\\Product\" type=\"Acme\\Shop\\Model\\Product\"/>\n  <type name=\"Magento\\Catalog\\Model\\Product\">\n    <plugin name=\"acme.price\" type=\"Acme\\Shop\\Plugin\\Price\" sortOrder=\"10\"/>\n  </type>\n</config>\n";

    #[test]
    fn detection_gates_navigation() {
        let mock = workspace();
        // The workspace() fixture has the framework marker: navigation works.
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        assert_eq!(
            indexed(&mock).definition(&doc, Position::new(2, 76)).len(),
            1
        );
    }

    #[test]
    fn definition_on_preference_type_opens_class() {
        let mock = workspace();
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        let mut plugin = indexed(&mock);
        // Column inside `Acme\Shop\Model\Product` on line 2.
        let locations = plugin.definition(&doc, Position::new(2, 76));
        assert_eq!(locations.len(), 1, "{locations:?}");
        assert_eq!(
            locations[0].path,
            "/project/app/code/Acme/Shop/Model/Product.php"
        );
        assert_eq!(locations[0].range.start.line, 2);
    }

    #[test]
    fn definition_on_plugin_type_opens_plugin_class() {
        let mock = workspace();
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        let mut plugin = indexed(&mock);
        // Column inside `Acme\Shop\Plugin\Price` on line 4.
        let locations = plugin.definition(&doc, Position::new(4, 50));
        assert_eq!(locations.len(), 1, "{locations:?}");
        assert_eq!(
            locations[0].path,
            "/project/app/code/Acme/Shop/Plugin/Price.php"
        );
        assert_eq!(locations[0].range.start.line, 2);
    }

    #[test]
    fn plugin_class_markers_point_to_its_declaration() {
        let mock = workspace();
        mock.add_file(
            "vendor/composer/installed.json",
            r#"{"packages":[{"name":"magento/module-catalog","autoload":{"psr-4":{"Magento\\Catalog\\":""}}}]}"#,
        );
        mock.add_file(
            "/project/vendor/magento/module-catalog/Model/Product.php",
            "<?php\nnamespace Magento\\Catalog\\Model;\nclass Product {\n    public function execute() {}\n}\n",
        );
        let php = "<?php\nnamespace Acme\\Shop\\Plugin;\nclass Price {\n    public function beforeExecute($s) {}\n    public function helper() {}\n    public function afterExecute($s, $r) {}\n}\n";
        let doc = document("/project/app/code/Acme/Shop/Plugin/Price.php", "php", php);
        let markers = indexed(&mock).line_markers(&doc);
        let lines: Vec<u32> = markers.iter().map(|m| m.line).collect();
        assert_eq!(lines, [2, 3, 5], "{markers:?}");
        let targets: Vec<(&str, u32)> = markers
            .iter()
            .map(|m| {
                let target = m.target.as_ref().expect("target");
                (target.path.as_str(), target.range.start.line)
            })
            .collect();
        let core = "/project/vendor/magento/module-catalog/Model/Product.php";
        assert_eq!(
            targets,
            [
                ("/project/app/code/Acme/Shop/etc/di.xml", 4),
                (core, 3),
                (core, 3)
            ]
        );
    }

    #[test]
    fn php_markers_point_to_di_and_plugins() {
        let mock = workspace();
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n    public function execute() {}\n}\n";
        let doc = document("/project/app/code/Acme/Shop/Model/Product.php", "php", php);
        let mut plugin = indexed(&mock);
        let markers = plugin.line_markers(&doc);
        assert!(
            markers.iter().any(|m| m.tooltip.contains("Price")),
            "{markers:?}"
        );
        // Both handlers on the method line, same icon: the host offers a chooser.
        let handlers: Vec<(&str, u32)> = markers
            .iter()
            .filter(|m| m.line == 3)
            .map(|m| {
                assert_eq!(m.icon.as_deref(), Some("icons/plugin.svg"));
                let target = m.target.as_ref().expect("target");
                (target.path.as_str(), target.range.start.line)
            })
            .collect();
        let price = "/project/app/code/Acme/Shop/Plugin/Price.php";
        assert_eq!(handlers, [(price, 3), (price, 4)], "before, after");
        // di.xml preference marker on the class line.
        assert!(
            markers
                .iter()
                .any(|m| m.line == 2 && m.tooltip.contains("preference")),
            "{markers:?}"
        );
    }

    #[test]
    fn class_line_lists_xml_usages_from_vendor_layouts() {
        let mock = workspace();
        let layout = "/project/vendor/magento/module-x/view/frontend/layout/default.xml";
        mock.add_file(
            "vendor/magento/module-x/view/frontend/layout/default.xml",
            "<page>\n  <block class=\"Acme\\Shop\\Model\\Product\"/>\n</page>\n",
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n}\n";
        let doc = document("/project/app/code/Acme/Shop/Model/Product.php", "php", php);
        let targets: Vec<(String, u32)> = plugin
            .line_markers(&doc)
            .into_iter()
            .filter(|m| m.icon.as_deref() == Some("icons/xml.svg"))
            .map(|m| {
                let target = m.target.expect("target");
                (target.path, target.range.start.line)
            })
            .collect();
        assert!(targets.contains(&(layout.to_string(), 1)), "{targets:?}");
        let di = "/project/app/code/Acme/Shop/etc/di.xml";
        let preferences = targets
            .iter()
            .filter(|t| **t == (di.to_string(), 2))
            .count();
        assert_eq!(preferences, 1, "no duplicate entry: {targets:?}");
    }

    #[test]
    fn template_reference_opens_the_module_template() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Shop/view/frontend/templates/a/link.phtml",
            "<p>",
        );
        let mut plugin = indexed(&mock);
        let xml = "<block template=\"Acme_Shop::a/link.phtml\"/>\n<argument xsi:type=\"string\">Acme_Shop::a/link.phtml</argument>\n";
        let layout = document(
            "/project/app/code/Acme/Shop/view/frontend/layout/default.xml",
            "xml",
            xml,
        );
        let php = document(
            "/project/app/code/Acme/Shop/Model/Product.php",
            "php",
            "<?php\n$t = 'Acme_Shop::a/link.phtml';\n",
        );
        for (doc, at) in [
            (&layout, Position::new(0, 30)),
            (&layout, Position::new(1, 40)),
            (&php, Position::new(1, 10)),
        ] {
            let found = plugin.definition(doc, at);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0]
                    .path
                    .ends_with("view/frontend/templates/a/link.phtml")
            );
        }
    }

    #[test]
    fn xml_method_attribute_opens_the_method() {
        let mock = workspace();
        let mut plugin = indexed(&mock);
        let xml = "<route>\n  <service class=\"Acme\\Shop\\Model\\Product\"\n    method=\"execute\"/>\n</route>\n";
        let doc = document("/project/app/code/Acme/Shop/etc/webapi.xml", "xml", xml);
        let found = plugin.definition(&doc, Position::new(2, 14));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].range.start.line, 3);
    }

    /// `Child extends Base`, a package plugin on `Child`, a Web API route and a layout.
    fn inheritance() -> MockHost {
        let mock = workspace();
        mock.add_file(
            "/project/app/code/Acme/Shop/Model/Base.php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Base {\n    public function save() {}\n    public function load() {}\n}\n",
        );
        mock.add_file(
            "/project/app/code/Acme/Shop/Model/Child.php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Child extends Base\n{\n}\n",
        );
        mock.add_file(
            "/project/app/code/Acme/Shop/Plugin/ChildPlugin.php",
            "<?php\nnamespace Acme\\Shop\\Plugin;\nclass ChildPlugin {\n    public function beforeSave($subject) {}\n}\n",
        );
        mock.add_file(
            "vendor/m/a/etc/di.xml",
            "<config>\n  <type name=\"Acme\\Shop\\Model\\Child\">\n    <plugin name=\"p\" type=\"Acme\\Shop\\Plugin\\ChildPlugin\"/>\n  </type>\n</config>\n",
        );
        mock.add_file(
            "vendor/m/a/etc/webapi.xml",
            "<routes>\n  <service class=\"Acme\\Shop\\Model\\Base\" method=\"load\"/>\n</routes>\n",
        );
        mock.add_file(
            "vendor/m/a/view/frontend/layout/page.xml",
            "<page>\n  <block name=\"a.block\"/>\n</page>\n",
        );
        mock.add_file(
            "vendor/m/a/view/adminhtml/layout/page.xml",
            "<page>\n  <block name=\"a.block\"/>\n</page>\n",
        );
        mock.on_search(|_, _| {
            Ok(TextSearch {
                matches: Vec::new(),
                limit_hit: false,
            })
        });
        mock
    }

    #[test]
    fn inherited_methods_link_plugins_both_ways() {
        let mock = inheritance();
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let handler = document(
            "/project/app/code/Acme/Shop/Plugin/ChildPlugin.php",
            "php",
            "<?php\nnamespace Acme\\Shop\\Plugin;\nclass ChildPlugin {\n    public function beforeSave($subject) {}\n}\n",
        );
        let markers = plugin.line_markers(&handler);
        let target = markers
            .iter()
            .find(|m| m.line == 3)
            .and_then(|m| m.target.as_ref())
            .unwrap_or_else(|| panic!("{markers:?}"));
        assert!(target.path.ends_with("Model/Base.php"));
        assert_eq!(target.range.start.line, 3);

        let base = document(
            "/project/app/code/Acme/Shop/Model/Base.php",
            "php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Base {\n    public function save() {}\n    public function load() {}\n}\n",
        );
        let markers = plugin.line_markers(&base);
        let path_on = |line| {
            markers
                .iter()
                .filter(|m| m.line == line)
                .map(|m| m.target.as_ref().unwrap().path.clone())
                .collect::<Vec<_>>()
        };
        assert!(
            path_on(3)[0].ends_with("Plugin/ChildPlugin.php"),
            "{markers:?}"
        );
        assert!(path_on(4)[0].ends_with("etc/webapi.xml"), "{markers:?}");
        let route = markers.iter().find(|m| m.line == 4).unwrap();
        assert_eq!(route.icon.as_deref(), Some("icons/webapi.svg"));
    }

    #[test]
    fn overriding_methods_link_up_to_the_declaration() {
        let mock = inheritance();
        mock.add_file(
            "/project/app/code/Acme/Shop/Model/Saver.php",
            "<?php\nnamespace Acme\\Shop\\Model;\n/**\n * @method string own()\n */\ninterface Saver {\n    public function flush();\n    public function save();\n}\n",
        );
        let text = "<?php\nnamespace Acme\\Shop\\Model;\nclass Deep extends Child implements Saver {\n    public function __construct() {}\n    public function save() {}\n    public function flush() {}\n    private function load() {}\n    public function own() {}\n}\n";
        mock.add_file("/project/app/code/Acme/Shop/Model/Deep.php", text);
        let mut plugin = indexed(&mock);
        let doc = document("/project/app/code/Acme/Shop/Model/Deep.php", "php", text);
        let icons: Vec<_> = plugin
            .line_markers(&doc)
            .into_iter()
            .filter_map(|m| Some((m.line, m.icon?.rsplit('/').next()?.to_owned())))
            .collect();
        for expected in [(4, "up.svg"), (5, "up-i.svg"), (7, "up-i.svg")] {
            assert!(
                icons.contains(&(expected.0, expected.1.to_owned())),
                "{icons:?}"
            );
        }
        let ups: Vec<_> = plugin
            .line_markers(&doc)
            .into_iter()
            .filter(|m| m.icon.as_deref().is_some_and(|i| i.starts_with("icons/up")))
            .map(|m| {
                let target = m.target.unwrap();
                let file = target.path.rsplit('/').next().unwrap().to_owned();
                (m.line, file, target.range.start.line)
            })
            .collect();
        assert_eq!(
            ups,
            [
                (4, "Saver.php".to_owned(), 7),
                (4, "Base.php".to_owned(), 3),
                (5, "Saver.php".to_owned(), 6),
                (7, "Saver.php".to_owned(), 3)
            ]
        );
    }

    #[test]
    fn preference_of_the_last_module_gets_the_down_marker() {
        let mock = inheritance();
        let saver = "<?php\nnamespace Acme\\Shop\\Model;\ninterface Saver {\n    public function flush();\n}\n";
        mock.add_file("/project/app/code/Acme/Shop/Model/Saver.php", saver);
        for (module, name) in [("Early", "Acme_Early"), ("Other", "Acme_Other")] {
            let dir = format!("/project/app/code/Acme/{module}");
            mock.add_file(
                &format!("{dir}/etc/module.xml"),
                &format!("<config><module name=\"{name}\"/></config>"),
            );
            mock.add_file(
                &format!("{dir}/etc/di.xml"),
                &format!("<config>\n  <preference for=\"Acme\\Shop\\Model\\Saver\" type=\"Acme\\{module}\\Model\\Disk\"/>\n</config>\n"),
            );
            mock.add_file(
                &format!("{dir}/Model/Disk.php"),
                &format!("<?php\nnamespace Acme\\{module}\\Model;\nclass Disk {{\n    public function flush() {{}}\n}}\n"),
            );
        }
        let doc = document("/project/app/code/Acme/Shop/Model/Saver.php", "php", saver);
        let downs = |plugin: &mut MagentoPlugin| {
            let found: Vec<_> = plugin
                .line_markers(&doc)
                .into_iter()
                .filter(|m| m.icon.as_deref() == Some("icons/down-i.svg"))
                .map(|m| m.target.unwrap().path)
                .collect();
            found
        };
        // No load order known: both candidates.
        assert_eq!(downs(&mut indexed(&mock)).len(), 2);
        mock.add_file(
            "app/etc/config.php",
            "<?php\nreturn ['modules' => [\n    'Acme_Other' => 1,\n    'Acme_Early' => 1,\n]];\n",
        );
        let found = downs(&mut indexed(&mock));
        assert!(
            found.len() == 2 && found[0].ends_with("Early/Model/Disk.php"),
            "{found:?}"
        );

        // Both directions on one line share one icon, so the menu has both.
        let text = "<?php\nnamespace Acme\\Early\\Model;\nclass Disk implements \\Acme\\Shop\\Model\\Saver {\n    public function flush() {}\n}\n";
        mock.add_file("/project/app/code/Acme/Early/Model/Disk.php", text);
        mock.add_file(
            "app/code/Acme/Again/etc/di.xml",
            "<config>\n  <preference for=\"Acme\\Early\\Model\\Disk\" type=\"Acme\\Other\\Model\\Disk\"/>\n</config>\n",
        );
        let mut plugin = MagentoPlugin::default();
        let project = mock.invocation().project().unwrap();
        index::reload(&project, "/project");
        let disk = document("/project/app/code/Acme/Early/Model/Disk.php", "php", text);
        let icons: Vec<_> = plugin
            .line_markers(&disk)
            .into_iter()
            .filter(|m| m.line == 3)
            .filter_map(|m| m.icon)
            .collect();
        assert_eq!(icons, ["icons/updown-i.svg", "icons/updown-i.svg"]);
        std::mem::drop(plugin);

        // A class standing behind the interface leads down too.
        let core = "<?php\nnamespace Acme\\Shop\\Model;\nclass Core implements Saver {\n    public function flush() {}\n}\n";
        mock.add_file("/project/app/code/Acme/Shop/Model/Core.php", core);
        mock.add_file(
            "app/code/Acme/Base/etc/module.xml",
            "<config><module name=\"Acme_Base\"/></config>",
        );
        mock.add_file(
            "app/code/Acme/Base/etc/di.xml",
            "<config>\n  <preference for=\"Acme\\Shop\\Model\\Saver\" type=\"Acme\\Shop\\Model\\Core\"/>\n</config>\n",
        );
        mock.add_file(
            "app/etc/config.php",
            "<?php\nreturn ['modules' => [\n    'Acme_Base' => 1,\n    'Acme_Other' => 1,\n    'Acme_Early' => 1,\n]];\n",
        );
        let doc = document("/project/app/code/Acme/Shop/Model/Core.php", "php", core);
        let mut plugin = MagentoPlugin::default();
        let project = mock.invocation().project().unwrap();
        index::reload(&project, "/project");
        let first = plugin
            .line_markers(&doc)
            .into_iter()
            .find(|m| m.icon.as_deref() == Some("icons/updown-i.svg"))
            .and_then(|m| m.target);
        assert!(
            first
                .as_ref()
                .is_some_and(|t| t.path.ends_with("Other/Model/Disk.php")),
            "{first:?}"
        );
    }

    #[test]
    fn competing_preferences_warn_unless_a_sequence_orders_them() {
        let mock = inheritance();
        let di = |to: &str| {
            format!("<config>\n  <preference for=\"A\\Saver\" type=\"{to}\"/>\n</config>\n")
        };
        for (module, sequence) in [("One", ""), ("Two", "One"), ("Rival", "")] {
            let dir = format!("/project/app/code/Acme/{module}");
            let sequence = if sequence.is_empty() {
                String::new()
            } else {
                format!("<sequence><module name=\"Acme_{sequence}\"/></sequence>")
            };
            mock.add_file(
                &format!("{dir}/etc/module.xml"),
                &format!("<config><module name=\"Acme_{module}\">{sequence}</module></config>"),
            );
            mock.add_file(
                &format!("{dir}/etc/di.xml"),
                &di(&format!("Acme\\{module}\\Disk")),
            );
        }
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let mut conflicts = |module: &str| {
            let path = format!("/project/app/code/Acme/{module}/etc/di.xml");
            let doc = document(&path, "xml", &di(&format!("Acme\\{module}\\Disk")));
            let mut found: Vec<String> = plugin
                .inspect(&doc)
                .into_iter()
                .map(|d| d.message)
                .filter(|m| m.contains("also replaces"))
                .map(|m| m.split(' ').next().unwrap().to_owned())
                .collect();
            found.sort();
            found
        };
        assert_eq!(conflicts("One"), ["Acme_Rival"]);
        assert_eq!(conflicts("Two"), ["Acme_Rival"]);
        assert_eq!(conflicts("Rival"), ["Acme_One", "Acme_Two"]);
    }

    #[test]
    fn a_changed_di_xml_rebuilds_the_index_and_refreshes_markers() {
        let mock = inheritance();
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        mock.add_file(
            "app/code/Acme/New/etc/di.xml",
            "<config><preference for=\"A\\B\" type=\"C\\D\"/></config>",
        );
        let before = mock.line_marker_refreshes().len();
        plugin.handle_events(
            &[changed("/project/app/code/Acme/New/etc/di.xml")],
            &mock.invocation(),
        );
        assert_eq!(mock.line_marker_refreshes().len(), before + 1);
        let index = index::stored("/project").unwrap();
        assert!(
            index.di.iter().any(|f| f.path.contains("Acme/New")),
            "{index:?}"
        );
    }

    #[test]
    fn a_sibling_preference_that_does_not_override_is_no_way_down() {
        let mock = inheritance();
        let child = "<?php\nnamespace Acme\\Shop\\Model;\nclass Child extends Base\n{\n    public function save() {}\n}\n";
        mock.add_file("/project/app/code/Acme/Shop/Model/Child.php", child);
        mock.add_file(
            "/project/app/code/Acme/Shop/Model/Twin.php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Twin extends Base\n{\n}\n",
        );
        mock.add_file(
            "app/code/Acme/Again/etc/di.xml",
            "<config>\n  <preference for=\"Acme\\Shop\\Model\\Base\" type=\"Acme\\Shop\\Model\\Child\"/>\n  <preference for=\"Acme\\Shop\\Model\\Base\" type=\"Acme\\Shop\\Model\\Twin\"/>\n</config>\n",
        );
        let mut plugin = indexed(&mock);
        let doc = document("/project/app/code/Acme/Shop/Model/Child.php", "php", child);
        let markers = plugin.line_markers(&doc);
        assert!(
            markers
                .iter()
                .all(|m| !m.icon.as_deref().unwrap().contains("down")),
            "{markers:?}"
        );
    }

    #[test]
    fn markers_are_cached_until_an_index_changes() {
        let mock = inheritance();
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let text = "<?php\nnamespace Acme\\Shop\\Model;\nclass Child extends Base\n{\n    public function save() {}\n}\n";
        let doc = document("/project/app/code/Acme/Shop/Model/Child.php", "php", text);
        let first = plugin.line_markers(&doc).len();
        assert!(first > 0);
        assert_eq!(plugin.markers.len(), 1);
        let asked = mock.line_marker_refreshes().len();
        assert_eq!(plugin.line_markers(&doc).len(), first);
        assert_eq!(
            mock.line_marker_refreshes().len(),
            asked,
            "a cached answer asks again"
        );
        plugin.handle_events(
            &[changed("/project/app/code/Acme/New/etc/di.xml")],
            &mock.invocation(),
        );
        assert!(plugin.markers.is_empty());
    }

    #[test]
    fn a_tag_over_two_lines_keeps_its_marker_and_warnings_are_published() {
        let mock = inheritance();
        let mut plugin = indexed(&mock);
        let xml = "<config>\n  <preference for=\"A\\B\"\n      type=\"Acme\\Shop\\Model\\Base\"/>\n</config>\n";
        let di = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", xml);
        let lines: Vec<_> = plugin.line_markers(&di).iter().map(|m| m.line).collect();
        assert_eq!(lines, [1]);
        let layout = document(
            "/project/app/code/Acme/Shop/view/frontend/layout/x.xml",
            "xml",
            "<page>\n  <block cacheable=\"false\"/>\n</page>\n",
        );
        assert!(plugin.diagnostics(&layout).is_empty());
        assert_eq!(mock.diagnostics()[&layout.path].len(), 1);
    }

    #[test]
    fn a_focused_xml_file_gets_its_warnings_without_being_asked() {
        let mock = inheritance();
        let path = "/project/app/code/Acme/Shop/view/frontend/layout/x.xml";
        mock.add_file(path, "<page>\n  <block cacheable=\"false\"/>\n</page>\n");
        let mut plugin = indexed(&mock);
        plugin.handle_events(
            &[Event::EditorFocused(Some(path.into()))],
            &mock.invocation(),
        );
        assert_eq!(mock.diagnostics()[path].len(), 1);
    }

    #[test]
    fn layout_references_open_declarations_of_the_same_area() {
        let mock = inheritance();
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let doc = document(
            "/project/app/code/Acme/Shop/view/frontend/layout/x.xml",
            "xml",
            "<page>\n  <update handle=\"page\"/>\n  <referenceBlock name=\"a.block\"/>\n</page>\n",
        );
        for (line, column) in [(1, 18), (2, 26)] {
            let found = plugin.definition(&doc, Position::new(line, column));
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].path.ends_with("frontend/layout/page.xml"));
        }
    }

    #[test]
    fn event_names_complete_and_uncacheable_layout_warns() {
        let mock = inheritance();
        mock.add_file(
            "app/code/Acme/Shop/etc/events.xml",
            "<config>\n  <event name=\"customer_logout\"/>\n</config>\n",
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let events = document(
            "/project/app/code/Acme/Shop/etc/frontend/events.xml",
            "xml",
            "<config>\n  <event name=\"cus\">\n</config>\n",
        );
        let items = plugin.completion(&events, Position::new(1, 18), None);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].label, "customer_logout");
        assert_eq!(items[0].replace.unwrap().start.character, 15);
        assert!(
            plugin
                .completion(&events, Position::new(0, 8), None)
                .is_empty()
        );

        let layout = document(
            "/project/app/code/Acme/Shop/view/frontend/layout/x.xml",
            "xml",
            "<page>\n  <block name=\"a\" cacheable=\"false\"/>\n</page>\n",
        );
        let found = plugin.inspect(&layout);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].range.start.line, 1);
    }

    #[test]
    fn missing_classes_and_wrong_module_names_warn() {
        let mock = workspace();
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let di = document(
            "/project/app/code/Acme/Shop/etc/di.xml",
            "xml",
            r#"<config>
  <!-- <preference for="Acme\Shop\Gone" type="Acme\Shop\Gone"/> -->
  <preference for="Acme\Shop\Model\Product" type="Acme\Shop\Model\Nope"/>
  <virtualType name="Acme\Shop\Virtual" type="Acme\Shop\Model\ProductFactory"/>
  <type name="Acme\Shop\Virtual">
    <arguments>
      <argument name="a" xsi:type="object">Acme\Sohp\Model\Product</argument>
      <argument name="b" xsi:type="object">Other\Lib\Thing</argument>
    </arguments>
  </type>
</config>
"#,
        );
        let found: Vec<String> = plugin.inspect(&di).into_iter().map(|d| d.message).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].contains("Model\\Nope") && found[1].contains("Sohp"),
            "{found:?}"
        );

        for (path, language, text) in [
            (
                "/project/app/code/Acme/Shop/etc/module.xml",
                "xml",
                "<config>\n <module name=\"Acme_Shp\">\n  <sequence><module name=\"Magento_Store\"/></sequence>\n </module>\n</config>\n",
            ),
            (
                "/project/app/code/Acme/Shop/registration.php",
                "php",
                "<?php\nComponentRegistrar::register(ComponentRegistrar::MODULE, 'Acme_Shp', __DIR__);\n",
            ),
        ] {
            let found = plugin.inspect(&document(path, language, text));
            assert_eq!(found.len(), 1, "{path}");
            assert!(found[0].message.contains("Acme_Shop"));
            assert_eq!(found[0].range.start.line, 1);
        }
    }

    #[test]
    fn generated_names_element_text_and_module_names_navigate() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Shop/etc/module.xml",
            r#"<config><module name="Acme_Shop"/></config>"#,
        );
        let mut plugin = indexed(&mock);
        let xml = "<config>\n <a xsi:type=\"object\">Acme\\Shop\\Model\\Product</a>\n <type name=\"Acme\\Shop\\Model\\ProductFactory\"/>\n <sequence><module name=\"Acme_Shop\"/></sequence>\n</config>\n";
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", xml);
        for (line, column, file) in [
            (1, 30, "Model/Product.php"),
            (2, 20, "Model/Product.php"),
            (3, 28, "etc/module.xml"),
        ] {
            let found = plugin.definition(&doc, Position::new(line, column));
            assert_eq!(found.len(), 1, "line {line}: {found:?}");
            assert!(found[0].path.ends_with(file), "{found:?}");
        }
    }

    #[test]
    fn wrong_plugin_names_and_system_models_warn() {
        let mock = workspace();
        mock.add_file(
            "vendor/magento/module-x/etc/di.xml",
            "<config><type name=\"Acme\\Shop\\Model\\Product\"><plugin name=\"core\" type=\"Acme\\Shop\\Plugin\\Price\"/></type></config>",
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let di = document(
            "/project/app/code/Acme/Shop/etc/frontend/di.xml",
            "xml",
            r#"<config>
  <type name="Acme\Shop\Model\Product">
    <plugin name="core" disabled="true"/>
    <plugin name="coer" disabled="true"/>
    <plugin name="core" type="Acme\Shop\Model\Product"/>
  </type>
</config>
"#,
        );
        let found: Vec<String> = plugin.inspect(&di).into_iter().map(|d| d.message).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].contains("coer") && found[1].contains("already used"),
            "{found:?}"
        );

        // Areas never loaded together, and the same class with a leading `\`.
        mock.add_file(
            "app/code/Acme/Shop/etc/graphql/di.xml",
            "<config><type name=\"A\\B\"><plugin name=\"n\" type=\"C\\D\"/></type></config>",
        );
        mock.add_file(
            "app/code/Acme/Shop/etc/webapi_rest/di.xml",
            "<config><type name=\"A\\E\"><plugin name=\"n\" type=\"\\C\\D\"/></type></config>",
        );
        plugin
            .run_command("reload-index", &mock.invocation(), None)
            .unwrap();
        let admin = document(
            "/project/app/code/Acme/Shop/etc/adminhtml/di.xml",
            "xml",
            "<config><type name=\"A\\B\"><plugin name=\"n\" type=\"X\\Y\"/></type></config>",
        );
        let global = document(
            "/project/app/code/Acme/Shop/etc/di.xml",
            "xml",
            "<config><type name=\"A\\E\"><plugin name=\"n\" type=\"C\\D\"/></type></config>",
        );
        for doc in [admin, global] {
            let found = plugin.inspect(&doc);
            assert!(
                !found.iter().any(|d| d.message.contains("already used")),
                "{found:?}"
            );
        }

        let system = document(
            "/project/app/code/Acme/Shop/etc/adminhtml/system.xml",
            "xml",
            "<config>\n <source_model>Acme\\Shop\\Model\\Product</source_model>\n <backend_model>Acme\\Shop\\Model\\Nope</backend_model>\n</config>\n",
        );
        let found = plugin.inspect(&system);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].range.start.line, 2);
    }

    #[test]
    fn virtual_type_name_opens_its_declaration() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Shop/etc/frontend/di.xml",
            "<config>\n <virtualType name=\"ShopValidator\" type=\"Acme\\Shop\\Model\\Product\"/>\n</config>\n",
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let doc = document(
            "/project/app/code/Acme/Shop/etc/di.xml",
            "xml",
            "<config>\n <a xsi:type=\"object\">ShopValidator</a>\n <type name=\"ShopValidator\"/>\n</config>\n",
        );
        for (line, column) in [(1, 26), (2, 18)] {
            let found = plugin.definition(&doc, Position::new(line, column));
            assert_eq!(found.len(), 1, "line {line}: {found:?}");
            assert!(found[0].path.ends_with("frontend/di.xml"), "{found:?}");
            assert_eq!(found[0].range.start.line, 1);
        }
    }

    #[test]
    fn observer_names_navigate_and_methods_complete() {
        let mock = workspace();
        mock.add_file(
            "vendor/magento/module-x/etc/di.xml",
            "<config><type name=\"A\\B\"><plugin name=\"p\" type=\"C\\D\"/></type></config>",
        );
        mock.add_file(
            "vendor/magento/module-x/etc/events.xml",
            "<config><event name=\"logout\">\n <observer name=\"core\" instance=\"C\\D\"/>\n</event></config>",
        );
        mock.add_file(
            "app/code/Acme/Shop/Model/Job.php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Job\n{\n    public function run() {}\n    private function hidden() {}\n    public function __construct() {}\n}\n",
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let events = document(
            "/project/app/code/Acme/Shop/etc/events.xml",
            "xml",
            "<config><event name=\"logout\">\n <observer name=\"core\" disabled=\"true\"/>\n <observer name=\"croe\" disabled=\"true\"/>\n</event></config>",
        );
        let found = plugin.inspect(&events);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("croe"), "{found:?}");
        let target = plugin.definition(&events, Position::new(1, 18));
        assert_eq!(target.len(), 1, "{target:?}");
        assert!(target[0].path.contains("module-x"), "{target:?}");

        let crontab = document(
            "/project/app/code/Acme/Shop/etc/crontab.xml",
            "xml",
            "<config><job name=\"j\" instance=\"Acme\\Shop\\Model\\Job\" method=\"\"/></config>",
        );
        let column = crontab.text.find("method=\"").unwrap() + "method=\"".len();
        let items = plugin.completion(&crontab, Position::new(0, column as u32), None);
        let names: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(names, ["run"]);
    }

    #[test]
    fn method_missing_on_the_interface_opens_the_preference() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Shop/etc/frontend/di.xml",
            "<config><preference for=\"Acme\\Shop\\Model\\Request\" type=\"Acme\\Shop\\Model\\Http\"/></config>",
        );
        mock.add_file(
            "app/code/Acme/Shop/Model/Request.php",
            "<?php\nnamespace Acme\\Shop\\Model;\ninterface Request\n{\n    public function getParam($key);\n}\n",
        );
        mock.add_file(
            "app/code/Acme/Shop/Model/Http.php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Http implements Request\n{\n    public function getParam($key) {}\n    public function getRouteName() {}\n}\n",
        );
        let mut plugin = indexed(&mock);
        let doc = document(
            "/project/app/code/Acme/Shop/Model/Front.php",
            "php",
            "<?php\nnamespace Acme\\Shop\\Model;\nclass Front\n{\n    function run(Request $request) {\n        $x = 'a_' . $request->getRouteName();\n        $request->getParam(1);\n        $this->request->getRouteName();\n    }\n}\n",
        );
        for line in [5, 7] {
            let column = doc
                .text
                .lines()
                .nth(line)
                .unwrap()
                .find("getRoute")
                .unwrap()
                + 2;
            let found = plugin.definition(&doc, Position::new(line as u32, column as u32));
            assert_eq!(found.len(), 1, "line {line}: {found:?}");
            assert!(found[0].path.ends_with("Model/Http.php"), "{found:?}");
            assert_eq!(found[0].range.start.line, 5);
        }
        // Declared on the interface: the PHP language server answers.
        assert!(plugin.definition(&doc, Position::new(6, 20)).is_empty());
    }

    #[test]
    fn setup_application_classes_are_known() {
        let mock = workspace();
        mock.add_dir("vendor/magento/framework");
        mock.add_file(
            "setup/src/Magento/Setup/Module/Setup.php",
            "<?php class Setup {}",
        );
        mock.add_file(
            "vendor/composer/installed.json",
            r#"{"packages":[{"name":"magento/framework","install-path":"../magento/framework","autoload":{"psr-4":{"Magento\\Framework\\":""}}}]}"#,
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let di = document(
            "/project/app/etc/di.xml",
            "xml",
            "<config><preference for=\"Magento\\Setup\\Module\\Setup\" type=\"\\Magento\\Setup\\Module\\Nope\"/></config>",
        );
        let found = plugin.inspect(&di);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("Nope"), "{found:?}");
    }

    #[test]
    fn dispatched_event_name_opens_its_observers() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Shop/etc/events.xml",
            "<config>\n  <event name=\"customer_logout\">\n  </event>\n</config>\n",
        );
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let php = "<?php\n$m->dispatch('customer_logout');\n$m->dispatch(\n    'customer_logout'\n);\n$m->get('customer_logout');\n";
        let doc = document("/project/app/code/Acme/Shop/Model/Session.php", "php", php);
        for at in [Position::new(1, 20), Position::new(3, 8)] {
            let found = plugin.definition(&doc, at);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].range.start.line, 1);
        }
        assert!(plugin.definition(&doc, Position::new(5, 12)).is_empty());
    }

    #[test]
    fn event_name_opens_its_dispatch_calls() {
        let mock = workspace();
        mock.add_file(
            "vendor/m/Session.php",
            "<?php\n$this->m->dispatch('customer_logout', []);\n$this->m->dispatch(\n    'customer_logout'\n);\n",
        );
        // The IDE does the search; the mock answers with its `dispatch(` lines.
        mock.on_search(|query, _| {
            assert_eq!(query.pattern, "dispatch(");
            let hit = |line, text: &str| TextMatch {
                location: Location {
                    path: "/project/vendor/m/Session.php".into(),
                    range: Range::new(Position::new(line, 0), Position::new(line, 0)),
                },
                line: text.into(),
            };
            Ok(TextSearch {
                matches: vec![
                    hit(1, "$this->m->dispatch('customer_logout', []);"),
                    hit(2, "$this->m->dispatch("),
                    hit(5, "$this->m->dispatch('customer_logout' . $suffix);"),
                ],
                limit_hit: false,
            })
        });
        let mut plugin = indexed(&mock);
        plugin.handle_events(&[], &mock.invocation());
        let xml = "<config>\n  <event name=\"customer_logout\">\n  </event>\n</config>\n";
        let doc = document("/project/app/code/Acme/Shop/etc/events.xml", "xml", xml);
        let found = plugin.definition(&doc, Position::new(1, 20));
        let lines: Vec<u32> = found.iter().map(|l| l.range.start.line).collect();
        assert_eq!(lines, [1, 2], "{found:?}");
    }

    #[test]
    fn xml_markers_point_to_classes() {
        let mock = workspace();
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        let mut plugin = indexed(&mock);
        let markers = plugin.line_markers(&doc);
        assert_eq!(markers.len(), 2, "{markers:?}");
        assert!(
            markers.iter().any(|m| m.target.as_ref().unwrap().path
                == "/project/app/code/Acme/Shop/Model/Product.php")
        );
        assert!(
            markers.iter().any(|m| m.target.as_ref().unwrap().path
                == "/project/app/code/Acme/Shop/Plugin/Price.php")
        );
    }

    #[test]
    fn a_long_class_name_is_clickable_anywhere() {
        let mock = workspace();
        let long =
            "Acme\\Shop\\Model\\ResourceModel\\Product\\Indexer\\Eav\\Something\\VeryLongClassName";
        assert!(long.len() > 64);
        mock.add_file(
            &format!("app/code/{}.php", long.replace('\\', "/")),
            "<?php\nclass VeryLongClassName {}\n",
        );
        let xml = format!("<config>\n<preference for=\"A\\B\" type=\"{long}\"/>\n</config>");
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", &xml);
        let col = xml.lines().nth(1).unwrap().find("VeryLong").unwrap() as u32;
        let mut p = indexed(&mock);
        assert_eq!(
            p.definition(&doc, Position::new(1, col - 50)).len(),
            1,
            "near start"
        );
        assert_eq!(
            p.definition(&doc, Position::new(1, col + 4)).len(),
            1,
            "on short name"
        );
    }

    #[test]
    fn a_leading_backslash_is_the_same_class() {
        let mock = workspace();
        let xml = "<config>\n<preference for=\"\\A\\B\" type=\"\\Acme\\Shop\\Model\\Product\"/>\n</config>";
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", xml);
        let mut p = indexed(&mock);
        let d = p.definition(&doc, Position::new(1, 50)).len();
        let m = p.line_markers(&doc).len();
        assert_eq!((d, m), (1, 1), "definition, marker");
    }

    #[test]
    fn a_leading_backslash_keeps_plugin_markers() {
        let mock = workspace();
        mock.add_file("app/code/Acme/Shop/etc/di.xml", "<config><type name=\"\\Acme\\Shop\\Model\\Product\"><plugin name=\"p\" type=\"\\Acme\\Shop\\Plugin\\Price\"/></type></config>");
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n    public function execute() {}\n}\n";
        let m = p.line_markers(&document(
            "/project/app/code/Acme/Shop/Model/Product.php",
            "php",
            php,
        ));
        assert!(m.iter().any(|m| m.line == 3), "{m:?}");
    }

    #[test]
    fn app_etc_preferences_lead_down() {
        let mock = workspace();
        let iface = "<?php\nnamespace Acme\\Shop\\Model;\ninterface Req {\n    public function execute();\n}\n";
        mock.add_file("app/code/Acme/Shop/Model/Req.php", iface);
        mock.add_file("app/etc/di.xml", "<config><preference for=\"Acme\\Shop\\Model\\Req\" type=\"Acme\\Shop\\Model\\Product\"/></config>");
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        let m = p.line_markers(&document(
            "/project/app/code/Acme/Shop/Model/Req.php",
            "php",
            iface,
        ));
        assert!(
            m.iter()
                .any(|m| m.icon.as_deref() == Some("icons/down-i.svg")),
            "{m:?}"
        );
    }

    #[test]
    fn a_changed_xml_replaces_what_it_declared() {
        let mock = workspace();
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        mock.add_file("app/code/Acme/Shop/etc/di.xml", "<config>\n\n\n\n  <preference for=\"Magento\\Catalog\\Model\\Product\" type=\"Acme\\Shop\\Model\\Product\"/>\n  <virtualType name=\"Acme\\Shop\\NewVirtual\" type=\"Acme\\Shop\\Model\\Product\"/></config>");
        let changed = openidea_plugin::FilesChanged {
            modified: vec!["/project/app/code/Acme/Shop/etc/di.xml".into()],
            ..Default::default()
        };
        p.handle_events(&[Event::FilesChanged(changed)], &mock.invocation());
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n}\n";
        let m = p.line_markers(&document(
            "/project/app/code/Acme/Shop/Model/Product.php",
            "php",
            php,
        ));
        let l: Vec<_> = m
            .iter()
            .map(|m| {
                (
                    m.tooltip.clone(),
                    m.target.as_ref().unwrap().range.start.line,
                )
            })
            .collect();
        let other = document(
            "/project/app/code/Acme/Shop/etc/frontend/di.xml",
            "xml",
            "<config><type name=\"Acme\\Shop\\NewVirtual\"/></config>",
        );
        let w: Vec<_> = p.inspect(&other).into_iter().map(|d| d.message).collect();
        assert!(
            w.is_empty() && l.iter().all(|(_, n)| *n >= 4),
            "warnings {w:?}\nmarkers {l:?}"
        );
    }

    #[test]
    fn a_plugin_disabled_elsewhere_has_no_icon() {
        let mock = workspace();
        mock.add_file("app/code/Acme/Off/etc/di.xml", "<config><type name=\"Magento\\Catalog\\Model\\Product\"><plugin name=\"acme.price\" disabled=\"true\"/></type></config>");
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n    public function execute() {}\n}\n";
        let m = p.line_markers(&document(
            "/project/app/code/Acme/Shop/Model/Product.php",
            "php",
            php,
        ));
        assert!(
            !m.iter()
                .any(|m| m.icon.as_deref() == Some("icons/plugin.svg")),
            "{m:?}"
        );
    }

    #[test]
    fn an_area_chain_is_not_called_ignored() {
        let mock = workspace();
        let iface = "<?php\nnamespace Acme\\Shop\\Model;\ninterface Req {\n    public function execute();\n}\n";
        mock.add_file("app/code/Acme/Shop/Model/Req.php", iface);
        mock.add_file("app/code/Acme/Shop/Model/Two.php", "<?php\nnamespace Acme\\Shop\\Model;\nclass Two {\n    public function execute() {}\n}\n");
        mock.add_file("app/code/Acme/Shop/etc/di.xml", "<config><preference for=\"Acme\\Shop\\Model\\Req\" type=\"Acme\\Shop\\Model\\Product\"/></config>");
        mock.add_file("app/code/Acme/Shop/etc/frontend/di.xml", "<config><preference for=\"Acme\\Shop\\Model\\Product\" type=\"Acme\\Shop\\Model\\Two\"/></config>");
        let mut p = indexed(&mock);
        let m = p.line_markers(&document(
            "/project/app/code/Acme/Shop/Model/Req.php",
            "php",
            iface,
        ));
        assert!(!m.iter().any(|m| m.tooltip.contains("ignored")), "{m:?}");
    }

    #[test]
    fn other_projects_are_not_refreshed() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage", "events"]);
        let mut p = MagentoPlugin::default();
        for _ in 0..5 {
            p.handle_events(
                &[Event::EditorFocused(Some("/project/a.php".into()))],
                &mock.invocation(),
            );
        }
        assert!(
            mock.line_marker_refreshes().len() <= 1,
            "{}",
            mock.line_marker_refreshes().len()
        );
    }

    #[test]
    fn readonly_classes_and_enums_have_parents() {
        for h in [
            "readonly class A extends B {",
            "final readonly class A extends B {",
            "enum A: int implements B {",
        ] {
            assert_eq!(
                text::php_parents(&format!("<?php\nnamespace N;\n{h}\n}}\n")),
                ["N\\B"],
                "{h}"
            );
        }
    }

    #[test]
    fn a_comment_after_use_is_ignored() {
        assert_eq!(
            text::php_fqn("<?php\nnamespace N;\nuse X\\Y; // why\n", "Y"),
            "X\\Y"
        );
    }

    #[test]
    fn network_paths_keep_both_slashes() {
        let v = model::parse_installed_json(
            r#"{"packages":[{"name":"a/b","install-path":"../a/b","autoload":{"psr-4":{"A\\":""}}}]}"#,
            "//wsl.localhost/Ubuntu/www",
        );
        assert_eq!(v[0].base, "//wsl.localhost/Ubuntu/www/vendor/a/b");
    }

    #[test]
    fn cancelled_indexing_waits_for_the_reload_command() {
        let mock = workspace();
        let mut p = MagentoPlugin {
            cancelled: Some("/project".into()),
            ..Default::default()
        };
        p.handle_events(&[], &mock.invocation());
        assert!(index::usages("/project").is_none());
        p.run_command("reload-index", &mock.invocation(), None)
            .unwrap();
        assert!(index::usages("/project").is_some() && p.cancelled.is_none());
    }

    #[test]
    fn a_commented_preference_has_no_marker() {
        let mock = workspace();
        let xml = "<config>\n<!--\n<preference for=\"A\\B\" type=\"Acme\\Shop\\Model\\Product\"/>\n-->\n<preference for=\"A\\B\" type=\"Acme\\Shop\\Model\\Product\"/>\n</config>";
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", xml);
        let lines: Vec<_> = indexed(&mock)
            .line_markers(&doc)
            .iter()
            .map(|m| m.line)
            .collect();
        assert_eq!(lines, [4]);
    }

    #[test]
    fn an_index_of_an_older_format_is_built_again() {
        let mock = workspace();
        host::storage::set(
            "magento.index:/project",
            r#"{"root":"/project","modules":[],"psr4":[],"di":[]}"#,
        )
        .unwrap();
        assert!(index::stored("/project").is_none());
        indexed(&mock);
        assert!(index::stored("/project").is_some());
    }

    fn changed(path: &str) -> Event {
        Event::FilesChanged(openidea_plugin::FilesChanged {
            modified: vec![path.into()],
            ..Default::default()
        })
    }

    #[test]
    fn indexing_cancelled_from_the_command_does_not_restart() {
        let mock = workspace();
        let mut p = MagentoPlugin::default();
        // Not a Magento root for the moment: the build gives nothing, as a cancelled one.
        p.reindexed(None, "/project");
        p.handle_events(&[], &mock.invocation());
        assert!(index::usages("/project").is_none());
    }

    #[test]
    fn a_disabled_module_switches_no_plugin_off() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Off/etc/module.xml",
            "<config><module name=\"Acme_Off\"/></config>",
        );
        mock.add_file("app/code/Acme/Off/etc/di.xml", "<config><type name=\"Magento\\Catalog\\Model\\Product\"><plugin name=\"acme.price\" disabled=\"true\"/></type></config>");
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n    public function execute() {}\n}\n";
        let doc = document("/project/app/code/Acme/Shop/Model/Product.php", "php", php);
        for (enabled, shown) in [(1, false), (0, true)] {
            mock.add_file("app/etc/config.php", &format!("<?php\nreturn ['modules' => [\n 'Acme_Shop' => 1,\n 'Acme_Off' => {enabled},\n]];\n"));
            let markers = indexed(&mock).line_markers(&doc);
            let found = markers
                .iter()
                .any(|m| m.icon.as_deref() == Some("icons/plugin.svg"));
            assert_eq!(found, shown, "enabled={enabled} {markers:?}");
        }
    }

    #[test]
    fn a_layout_change_updates_usages_but_not_the_module_index() {
        let mock = workspace();
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        mock.add_file(
            "app/code/Acme/New/etc/di.xml",
            "<config><preference for=\"A\\B\" type=\"C\\D\"/></config>",
        );
        let layout = "/project/app/code/Acme/Shop/view/frontend/layout/x.xml";
        mock.add_file(layout, "<page><block name=\"new.block\"/></page>");
        p.handle_events(&[changed(layout)], &mock.invocation());
        assert!(p.usages.as_ref().unwrap().blocks.contains_key("new.block"));
        assert_eq!(index::stored("/project").unwrap().di.len(), 1);
    }

    #[test]
    fn a_virtual_type_name_may_start_with_a_backslash() {
        let mock = workspace();
        mock.add_file("app/code/Acme/Shop/etc/di.xml", "<config><virtualType name=\"\\Acme\\Shop\\Virt\" type=\"Acme\\Shop\\Model\\Product\"/></config>");
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        let other = document(
            "/project/app/code/Acme/Shop/etc/frontend/di.xml",
            "xml",
            "<config><type name=\"Acme\\Shop\\Virt\"/></config>",
        );
        assert!(p.inspect(&other).is_empty());
    }

    #[test]
    fn a_busy_plugin_asks_for_the_markers_the_ide_skipped() {
        let mock = workspace();
        let mut p = indexed(&mock);
        p.handle_events(&[], &mock.invocation());
        for name in ["Model/Product.php", "etc/di.xml"] {
            let path = format!("/project/app/code/Acme/Shop/{name}");
            let asked = mock.line_marker_refreshes().len();
            p.handle_events(&[Event::FileOpened(path)], &mock.invocation());
            assert!(mock.line_marker_refreshes().len() > asked, "{name}");
        }
        let asked = mock.line_marker_refreshes().len();
        p.diagnostics(&document(
            "/project/app/code/Acme/Shop/etc/di.xml",
            "xml",
            DI,
        ));
        assert!(mock.line_marker_refreshes().len() > asked, "after a check");
        // The IDE refuses absolute paths; the mock does not.
        p.line_markers(&document(
            "/project/app/code/Acme/Shop/etc/di.xml",
            "xml",
            DI,
        ));
        for (_, path) in mock.line_marker_refreshes() {
            assert!(path.is_none_or(|p| p.starts_with("app/")));
        }
    }

    fn fire(p: &mut MagentoPlugin, mock: &MockHost) -> bool {
        let Some((id, delay)) = mock.timers().into_iter().next() else {
            return false;
        };
        assert_eq!(delay, CHECK_MS);
        let fired = mock.fire_timer(&id).unwrap();
        p.handle_events(&[fired], &mock.invocation());
        true
    }

    #[test]
    fn an_index_built_while_the_ide_was_indexing_is_built_again() {
        let mock = workspace();
        let mut p = MagentoPlugin::default();
        p.handle_events(&[], &mock.invocation());
        let di = || index::stored("/project").unwrap().di.len();
        assert_eq!(di(), 1);
        // The IDE finds more files between the checks, without a change event.
        let add = |name: &str| {
            mock.add_file(
                &format!("app/code/Acme/{name}/etc/di.xml"),
                "<config><preference for=\"A\\B\" type=\"C\\D\"/></config>",
            );
        };
        add("One");
        assert!(fire(&mut p, &mock));
        add("Two");
        assert!(fire(&mut p, &mock));
        assert_eq!(di(), 1, "still growing");
        assert!(fire(&mut p, &mock));
        assert_eq!(di(), 3);
        assert!(
            index::usages("/project")
                .unwrap()
                .classes
                .contains_key("C\\D")
        );
        p.handle_events(&[], &mock.invocation());
        assert!(!fire(&mut p, &mock), "once a session");
    }

    #[test]
    fn a_failed_event_search_is_not_stored_and_is_retried() {
        let mock = workspace();
        mock.on_search(|_, _| Err(Error::Failed("project closed".into())));
        let mut p = MagentoPlugin::default();
        p.handle_events(&[], &mock.invocation());
        assert!(
            index::usages("/project").is_none(),
            "incomplete, so not stored"
        );
        mock.on_search(|_, _| {
            Ok(TextSearch {
                matches: Vec::new(),
                limit_hit: false,
            })
        });
        while fire(&mut p, &mock) {}
        assert!(index::usages("/project").is_some());
    }
}
