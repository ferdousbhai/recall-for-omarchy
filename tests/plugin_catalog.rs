//! The panel's translation catalogs (omarchy/plugin/i18n) against the QML that reads them: `en.json` lists exactly the
//! strings the panel translates, so a string added without a catalog entry, or left behind after its last use, fails
//! here; and every other catalog only translates what `en.json` has, with the same placeholders.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Read by the installer for the app launcher entry (src/desktop/install.rs), not by the QML.
const LAUNCHER_KEYS: [&str; 2] = ["desktop.name", "desktop.comment"];
/// Captions that are meant to be the same in every language: the brand name, and the `code:` / `lastbook:` prefixes
/// the engine looks for, and example values that have to be typed as shown.
const UNTRANSLATED: [&str; 6] =
    ["Recall", "code: ", "lastbook: ", "heic, csv", "/home/you/projects", "/home/you/Documents\\n/home/you/Pictures"];

fn plugin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("omarchy/plugin")
}

fn qml() -> Vec<(String, String)> {
    let mut files: Vec<_> = std::fs::read_dir(plugin())
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "qml"))
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(entry.path()).unwrap()))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no QML in {}", plugin().display());
    files
}

fn catalog(name: &str) -> BTreeMap<String, Value> {
    let path = plugin().join("i18n").join(name);
    serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The `%1`, `%2` holes of a string, or of every form of a plural entry.
fn placeholders(value: &Value) -> BTreeSet<String> {
    let texts: Vec<&str> = match value {
        Value::Object(forms) => forms.values().filter_map(Value::as_str).collect(),
        other => other.as_str().into_iter().collect(),
    };
    let mut found = BTreeSet::new();
    for text in texts {
        let bytes = text.as_bytes();
        for i in 0..bytes.len().saturating_sub(1) {
            if bytes[i] == b'%' && bytes[i + 1].is_ascii_digit() {
                found.insert(text[i..i + 2].to_string());
            }
        }
    }
    found
}

/// Every key the QML asks for, with whether it is asked for as a plural (`tn`).
fn used() -> BTreeMap<String, bool> {
    let mut keys = BTreeMap::new();
    for (name, text) in qml() {
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("strings.") {
            let after = &rest[pos + "strings.".len()..];
            let (plural, after_call) = if let Some(s) = after.strip_prefix("tn(") {
                (true, s)
            } else if let Some(s) = after.strip_prefix("t(") {
                (false, s)
            } else {
                rest = after;
                continue;
            };
            // A key built at run time could not be checked against the catalog, so every call names its key outright.
            let quoted = after_call.trim_start();
            let key = quoted
                .strip_prefix('"')
                .and_then(|s| s.split_once('"').map(|(key, _)| key))
                .unwrap_or_else(|| panic!("{name}: a strings.t() call without a literal key"));
            let earlier = keys.insert(key.to_string(), plural);
            assert!(earlier.is_none_or(|was| was == plural), "{name}: {key} is read both as a plural and as a plain string");
            rest = after_call;
        }
    }
    keys
}

fn is_language_catalog(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else { return false };
    let mut parts = stem.split('-');
    let Some(lang) = parts.next() else { return false };
    let valid_lang = (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase());
    match (parts.next(), parts.next()) {
        (None, None) => valid_lang,
        (Some(region), None) => valid_lang && region.len() == 2 && region.bytes().all(|b| b.is_ascii_uppercase()),
        _ => false,
    }
}

#[test]
fn english_lists_exactly_the_strings_the_panel_uses() {
    let english = catalog("en.json");
    let used = used();
    let listed: BTreeSet<&str> = english.keys().map(String::as_str).collect();
    let wanted: BTreeSet<&str> = used.keys().map(String::as_str).chain(LAUNCHER_KEYS).collect();
    let missing: Vec<_> = wanted.difference(&listed).collect();
    let unused: Vec<_> = listed.difference(&wanted).collect();
    assert!(missing.is_empty(), "used by the panel but not in en.json: {missing:?}");
    assert!(unused.is_empty(), "in en.json but no longer used: {unused:?}");
    for (key, value) in &english {
        if used.get(key) == Some(&true) {
            // English has two plural forms; a count goes through them rather than through a glued "N RESULTS".
            let forms = value.as_object().unwrap_or_else(|| panic!("{key} is counted, so it needs plural forms"));
            assert!(forms.contains_key("one") && forms.contains_key("other"), "{key} needs `one` and `other`");
            assert!(forms.values().all(|form| form.as_str().is_some_and(|text| text.contains("%1"))), "{key}: each form shows the count as %1");
        } else {
            assert!(value.as_str().is_some_and(|text| !text.trim().is_empty()), "{key} must be a non-empty string");
        }
    }
}

#[test]
fn other_catalogs_translate_only_what_english_has() {
    let english = catalog("en.json");
    for entry in std::fs::read_dir(plugin().join("i18n")).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Catalogs are named by Omarchy language code (da.json, pt-BR.json); anything else is never read.
        assert!(is_language_catalog(&name), "{name} is not an Omarchy language code");
        if name == "en.json" {
            continue;
        }
        for (key, value) in catalog(&name) {
            let source = english.get(&key).unwrap_or_else(|| panic!("{name}: {key} is not in en.json"));
            assert_eq!(placeholders(&value), placeholders(source), "{name}: {key} has other placeholders than English");
            match source {
                Value::Object(_) => assert!(value.get("other").is_some_and(Value::is_string), "{name}: {key} needs an `other` form"),
                _ => assert!(value.is_string(), "{name}: {key} must be a string"),
            }
        }
    }
}

#[test]
fn no_caption_is_written_straight_into_the_qml() {
    // What a person reads comes from the catalog. A quoted caption with a word in it is either on the short list of
    // things that are the same in every language, or it was forgotten.
    const PROPERTIES: [&str; 6] = ["text", "placeholderText", "hint", "label", "tooltipText", "message"];
    let is_word_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for (name, text) in qml() {
        for (colon, _) in text.match_indices(':') {
            let before = text[..colon].trim_end();
            let matched = PROPERTIES.iter().any(|prop| {
                before.strip_suffix(prop).is_some_and(|prefix| {
                    prefix.as_bytes().last().is_none_or(|&b| !is_word_byte(b))
                })
            });
            if !matched {
                continue;
            }
            let after = text[colon + 1..].trim_start();
            let Some(after_quote) = after.strip_prefix('"') else { continue };
            let Some((literal, _)) = after_quote.split_once('"') else { continue };
            let has_word = literal.as_bytes().windows(2).any(|w| w[0].is_ascii_alphabetic() && w[1].is_ascii_alphabetic());
            assert!(
                !has_word || UNTRANSLATED.contains(&literal),
                "{name}: \"{literal}\" is not translatable; read it with strings.t()"
            );
        }
    }
}

/// The plugin has two manifests. `omarchy/plugin/manifest.json` is beside the QML, for the copy `recall setup` makes
/// and the package ships. `manifest.json` at the root of the repository is what `omarchy plugin add <this repository>`
/// and the Omarchy plugin marketplace read: the clone is the plugin folder, so its entry points are paths into
/// `omarchy/plugin`. They are one plugin, and `bin/release` gives both the version.
#[test]
fn the_root_manifest_is_the_panels_manifest_with_paths_into_its_folder() {
    let read = |path: PathBuf| -> BTreeMap<String, Value> {
        serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    };
    let mut beside = read(plugin().join("manifest.json"));
    let mut root = read(Path::new(env!("CARGO_MANIFEST_DIR")).join("manifest.json"));
    // The marketplace shows the license; the file it names is the one at the root.
    assert_eq!(root.remove("license"), Some(Value::from("MIT")), "the root manifest names the license");
    assert!(std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("LICENSE")).unwrap().starts_with("MIT License"));
    let entries = |manifest: &mut BTreeMap<String, Value>| -> BTreeMap<String, String> {
        let entries = manifest.remove("entryPoints").expect("entryPoints");
        entries.as_object().unwrap().iter().map(|(kind, path)| (kind.clone(), path.as_str().unwrap().to_string())).collect()
    };
    let (beside_entries, root_entries) = (entries(&mut beside), entries(&mut root));
    assert!(!beside_entries.is_empty());
    let prefixed: BTreeMap<String, String> =
        beside_entries.iter().map(|(kind, file)| (kind.clone(), format!("omarchy/plugin/{file}"))).collect();
    assert_eq!(root_entries, prefixed, "the root manifest's entry points are the panel's, under omarchy/plugin/");
    for file in beside_entries.values() {
        assert!(plugin().join(file).is_file(), "{file} is an entry point, but not a file in omarchy/plugin");
    }
    assert_eq!(root, beside, "apart from `license` and the entry points' folder, the two manifests say the same");
    // The id is what people's shell.json and the marketplace know the plugin by: it matches the ferdousbhai.* namespace.
    assert_eq!(beside["id"], "ferdousbhai.recall");
    assert_eq!(beside["version"], env!("CARGO_PKG_VERSION"), "bin/release gives the manifests the version it releases");
}
