# Magento 2 for OpenIDEA

Magento 2 / Adobe Commerce / Mage-OS development support for [OpenIDEA](https://github.com/l0ng-ai/openidea).
Requires OpenIDEA 0.1.61 or newer.

## ✨ Features

- **Project detection** — a folder is a Magento root when it has
  `vendor/magento/framework`, `vendor/mage-os/framework` or
  `lib/internal/Magento/Framework`. Other projects get an empty index and no
  navigation, so the plugin stays quiet in non-Magento repositories.
- **Module index** — reads `app/code/*/*/etc/module.xml` (module name from
  `<module name="…"/>`) and `vendor/composer/installed.json` (PSR-4 prefixes,
  longest prefix wins). Every PHP class name resolves to its file: `app/code`
  first, then the owning Composer package. The index is built when a file is
  opened or focused, cached per project in plugin storage, built again once
  per IDE session when the IDE stops finding new files, and on demand
  with **Magento: Reload Module Index**. All projects share 64 MiB: when it is
  full, the indexes of other projects are removed and you are told so.
- **Go to declaration from `di.xml`** (`definition` provider, language `xml`):
  - `<preference for="…" type="Vendor\Module\…"/>` — clicking the `type` (or
    `for`) value opens the class file at its `class` line.
  - `<plugin type="Vendor\Module\Plugin\…"/>` — opens the plugin class.
  - In `events.xml`, an event name opens the `dispatch('<name>'` calls that
    trigger it (names built at run time are not found).
  - In PHP, the event name in `dispatch('<name>'` opens the `events.xml`
    declarations subscribing to it.
  - `method="…"` next to `class=` or `instance=` (`webapi.xml`, `crontab.xml`,
    observers) — opens that method.
- **Layout** — `referenceBlock`, `referenceContainer` and `move` names open the
  block or container declarations; `<update handle="…">` opens the layout files
  of that name.
- **Inheritance, packages and Web API** — plugin icons also follow parent
  classes and interfaces, include plugins declared in `vendor/`, and a method
  served by `webapi.xml` has a gutter icon leading to its route.
- **More clicks in XML** — `…Factory` and `…\Proxy` open the class they are
  generated from; class names between tags (`xsi:type="object"`,
  `source_model`) open too; a virtual type name opens its `<virtualType>`;
  `<observer name="…">` opens the other declarations of that observer;
  `<module name="…"/>` opens that module's `module.xml`.
- **Methods behind a preference** — `$request->getRouteName()` where the
  interface has no such method opens it in the class `di.xml` prefers.
- **Templates** — `Vendor_Module::path.phtml` in XML or PHP opens the module's
  template file. Theme overrides are not followed.
- **Bidirectional gutter markers** (`line-markers` provider):
  - In a PHP class — the class line points to the `di.xml` declarations that
    name it (`preference`, `type`) and to the plugin classes of the type; each
    method line points to every `before`/`around`/`after<Method>` handler that
    intercepts it, with a chooser when there are several. Plugins declared for a
    type this class is a preference *of* are included. The class line also lists
    every layout XML and `di.xml` in `app/` and `vendor/` naming the class. This
    list is built once on the first editor event; **Magento: Reload Module
    Index** rebuilds it.
  - A method that overrides or implements one of a parent class or interface has
    an up-arrow leading to that declaration, or a menu when several parents declare it.
  - A method of a class or interface replaced by a `preference` (also a class
    that is the preference of an interface) — a down-arrow to every class that
    overrides it, the winner first. With `app/etc/config.php` the module loaded
    last wins; the others are marked as ignored.
  - A plugin switched off with `disabled="true"` gets no icon.
  - Methods declared as `@method` in a parent's docblock get the up-arrow too.
  - Arrows to or from an interface carry an "I".
  - A line leading both ways has one up-down icon with a single menu.
  - **The first entry of that menu is the winner**, the class Magento runs (given `app/etc/config.php`).
    The IDE draws the menu, so the others cannot be labelled there; hover the
    icon to see which are ignored.
  - In `di.xml`, a warning when two non-Magento modules replace the same type
    and no `<sequence>` orders them.
  - In a plugin class — the class line points to its `<plugin>` declaration, and
    each `before`/`around`/`after<Method>` handler points to the intercepted
    method, whether the target declares it or inherits it.
  - In `di.xml` — markers on `<preference>`/`<plugin>` lines open the class.

## Setup: include `vendor/`

Magento git-ignores `vendor/`, and OpenIDEA shows plugins no git-ignored files.
Without the step below, the class-line XML list, plugins and Web API routes from
packages and the `events.xml` navigation only see `app/`.

1. Create a `.ignore` file in the project root with this line:

   ```
   !/vendor/*
   ```

2. Reopen the project and wait for indexing to finish.
3. Run **Magento: Reload Module Index**.

The IDE then indexes all of `vendor/`: the first indexing takes longer, and
project search also returns matches from `vendor/`.

## Settings

Settings › Plugins › Magento › General (the page also has a **Reload Module
Index** button):

| Key | Default | Meaning |
|---|---|---|
| `includeVendor` | `true` | Resolve class names from `vendor/` packages via `vendor/composer/installed.json` |
| `markerPhp` | `true` | Gutter markers in PHP classes |
| `markerXml` | `true` | Gutter markers in `di.xml` |

## Completion and warnings

- Event names inside `<event name="…">` of `events.xml`.
- A warning on `cacheable="false"` in any layout file.
- Public method names inside `method="…"` next to a `class=` or `instance=`.
- A warning when `events.xml` disables an observer nobody declares.
- A warning when `di.xml` disables a plugin nobody declares, or reuses a plugin
  name another file gave the same type.
- A warning on a class or virtual type that does not exist (`di.xml`,
  `events.xml`, `webapi.xml`, `crontab.xml`, `system.xml` models, layout
  `<block class>`).
- A warning when `module.xml` or `registration.php` of an `app/code` module
  does not name it after its directory.

## Commands

- `Magento: Reload Module Index` (`mushketer888.magento.reload-index`) —
  rebuilds the module/PSR-4/di.xml index and reports its size.

## Capabilities

- `project.read` — read project files and list them.
- `storage` — cache the module index and the XML class usages, per project.
- `events` — build both when a file is opened or focused, keep them current when
  `di.xml`, `module.xml`, `config.php`, `events.xml`, `webapi.xml` or layout
  files change under `app/`, and refresh markers after a save.

No network, no processes, no file writes.

## Limitations

- A plugin on a class is also shown on its parent's method, even when the class
  overrides that method.
- Plugin method names are resolved by scanning `function` declarations in the
  plugin class (no PHP parser); unconventional formatting may be missed.
- No `urn:magento:…` XSD validation (the XML language server owns schema checks).

## Build

```sh
cargo test                                  # MockHost, no IDE needed
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/openidea_plugin_magento.wasm dist/plugin.wasm
openidea-plugin check .                     # manifest + package validation
openidea-plugin pack . --key publisher.key --publisher <publisher>
```

## 📝 Changelog

### 0.3.1

- 🐛 Fixed: icons missing until **Reload Module Index** after opening a project
  the IDE was still indexing, or after changes made while it was closed.
- 💥 Fixed: the plugin could time out after 5 s while the IDE was indexing.
- 🐛 Fixed: an incomplete index stored when the project was closed during
  indexing.
- 📋 The IDE log says what each indexing found.

### 0.3.0

- ⬆️ A method leads up to every declaration it overrides or implements,
  including `@method` ones.
- ⬇️ It leads down to the classes a `preference` puts in its place, the winner
  first. Arrows to or from an interface carry an "I".
- ⚠️ A warning when two modules replace the same type with no `<sequence>`.
- 🌐 Web API routes have their own icon.
- 🔄 The index updates itself when XML under `app/` or `config.php` changes.
- 🐛 Fixed: icons and warnings silently not appearing on large files.
- 🐛 Fixed: no marker on a `di.xml` tag spanning several lines.
- 🐛 Fixed: class names longer than 64 characters or starting with `\`, plugins
  switched off in another file, `app/etc/di.xml` preferences, `readonly`
  classes and enums, commented-out tags, network paths.
- 🐛 Fixed: a cancelled indexing started again by itself.
- ❗ Requires OpenIDEA 0.1.61 or newer.

### 0.2.0

- 👂 `<observer name>` opens the other declarations of that observer, with a
  warning for disabling an unknown one.
- ⏰ Method name completion inside `method="…"`.
- 🔀 `$request->getRouteName()` opens the method in the class `di.xml` prefers.
- 🗂️ Each project keeps its own index: Magento projects no longer overwrite
  each other, and other projects cannot remove it.
- 💥 Fixed: the plugin could time out and stop right after a project opened.
- 🔔 A notification when index storage is full.

### 0.1.2

- 🏭 `…Factory` and `…\Proxy` open the class they are generated from.
- 🔤 Class names between tags (`xsi:type="object"`, `source_model`) are clickable.
- 📁 Module names in `<sequence>` and `routes.xml` open `module.xml`.
- 🧩 A virtual type name opens its `<virtualType>`.
- 👯 Warnings for disabling an unknown plugin or reusing a plugin name.
- ⚙️ Missing model classes in `system.xml` are reported.

### 0.1.1

- 🎨 `Vendor_Module::path.phtml` opens the template file.
- 🎯 `method="…"` in `webapi.xml`, `crontab.xml` and observers opens the method.
- 📦 Plugins declared in `vendor/` get gutter icons.
- 🧬 Plugins of parent classes and interfaces are shown too.
- 🌐 Service methods link to their `webapi.xml` route.
- 🧱 `referenceBlock`, `referenceContainer` and `<update handle>` in layout.
- ⚡ Event name completion in `events.xml`.
- 🔍 Warnings for `cacheable="false"`, unknown classes and wrong module names.

### 0.1.0

- 🚀 Initial release: project detection, module index, `di.xml` and `events.xml`
  navigation, gutter icons, settings page.

## License

Apache-2.0. Not affiliated with Adobe, Magento, or Mage-OS; product names are
used descriptively.
