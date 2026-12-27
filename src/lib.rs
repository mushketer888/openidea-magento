//! Magento 2 for OpenIDEA: project detection, module index, and
//! click-to-navigate between PHP classes and di.xml.

mod index;
mod model;
mod nav;
mod text;

use openidea_plugin::providers::{Document, LineMarker, Providers};
use openidea_plugin::{Context, Error, Event, EventKind, Invocation, Plugin, host, register_plugin};
use openidea_plugin::{Location, Position};

#[derive(Default)]
pub struct MagentoPlugin {
    /// In-memory copy of the stored usages, so providers do not parse them again.
    usages: Option<model::Usages>,
}

impl Plugin for MagentoPlugin {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        // Everything is lazy: the index builds on the first provider call and
        // lands in storage for later calls and sessions. The XML usages are too
        // slow for a provider call, so they are built on editor events.
        host::subscribe(EventKind::FileOpened)?;
        host::subscribe(EventKind::EditorFocused)?;
        Ok(())
    }

    fn handle_events(&mut self, _events: &[Event], ctx: &Invocation) {
        let Some(project) = ctx.project() else {
            return;
        };
        let Ok(root) = project.root() else {
            return;
        };
        if self.usages.as_ref().is_none_or(|u| u.root != root) {
            self.usages = index::usages(&root).or_else(|| index::build_usages(&project, &root));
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
                self.usages = index::build_usages(&project, &root);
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
    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        let Some(index) = self.index(doc) else {
            return Vec::new();
        };
        let usages = self.usages(&index.root);
        match doc.language.as_str() {
            "xml" => nav::xml_definition(&index, usages, doc, at),
            "php" => nav::php_definition(usages, doc, at),
            _ => Vec::new(),
        }
    }

    fn line_markers(&mut self, doc: &Document) -> Vec<LineMarker> {
        let Some(index) = self.index(doc) else {
            return Vec::new();
        };
        match doc.language.as_str() {
            "xml" => nav::xml_markers(&index, doc),
            "php" => nav::php_markers(&index, self.usages(&index.root), doc),
            _ => Vec::new(),
        }
    }
}

impl MagentoPlugin {
    /// The usages of `root`, loaded from storage once.
    fn usages(&mut self, root: &str) -> Option<&model::Usages> {
        if self.usages.as_ref().is_none_or(|u| u.root != root) {
            self.usages = index::usages(root);
        }
        self.usages.as_ref()
    }

    /// The document's project index (storage cache, else a fresh scan).
    fn index(&self, doc: &Document) -> Option<model::ModuleIndex> {
        let project = openidea_plugin::host::project_of(&doc.path)?;
        let root = project.root().ok()?;
        index::cached(&project, &root)
    }
}

register_plugin!(MagentoPlugin, providers);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{Range, TextMatch, TextSearch};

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
        let _mock = workspace();
        // The workspace() fixture has the framework marker: navigation works.
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        assert_eq!(
            MagentoPlugin::default().definition(&doc, Position::new(2, 76)).len(),
            1
        );
    }

    #[test]
    fn definition_on_preference_type_opens_class() {
        let _mock = workspace();
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        let mut plugin = MagentoPlugin::default();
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
        let _mock = workspace();
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        let mut plugin = MagentoPlugin::default();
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
        let markers = MagentoPlugin::default().line_markers(&doc);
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
            [("/project/app/code/Acme/Shop/etc/di.xml", 4), (core, 3), (core, 3)]
        );
    }

    #[test]
    fn php_markers_point_to_di_and_plugins() {
        let _mock = workspace();
        let php = "<?php\nnamespace Acme\\Shop\\Model;\nclass Product {\n    public function execute() {}\n}\n";
        let doc = document("/project/app/code/Acme/Shop/Model/Product.php", "php", php);
        let mut plugin = MagentoPlugin::default();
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
        let mut plugin = MagentoPlugin::default();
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
        let preferences = targets.iter().filter(|t| **t == (di.to_string(), 2)).count();
        assert_eq!(preferences, 1, "no duplicate entry: {targets:?}");
    }

    #[test]
    fn dispatched_event_name_opens_its_observers() {
        let mock = workspace();
        mock.add_file(
            "app/code/Acme/Shop/etc/events.xml",
            "<config>\n  <event name=\"customer_logout\">\n  </event>\n</config>\n",
        );
        let mut plugin = MagentoPlugin::default();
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
        let mut plugin = MagentoPlugin::default();
        plugin.handle_events(&[], &mock.invocation());
        let xml = "<config>\n  <event name=\"customer_logout\">\n  </event>\n</config>\n";
        let doc = document("/project/app/code/Acme/Shop/etc/events.xml", "xml", xml);
        let found = plugin.definition(&doc, Position::new(1, 20));
        let lines: Vec<u32> = found.iter().map(|l| l.range.start.line).collect();
        assert_eq!(lines, [1, 2], "{found:?}");
    }

    #[test]
    fn xml_markers_point_to_classes() {
        let _mock = workspace();
        let doc = document("/project/app/code/Acme/Shop/etc/di.xml", "xml", DI);
        let mut plugin = MagentoPlugin::default();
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
}
