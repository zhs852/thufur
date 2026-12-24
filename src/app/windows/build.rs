//! Fails on a string a language lacks, one no source uses, and placeholders
//! that differ from the English.
// The driver builder's kinds are unused here.
#[allow(dead_code)]
#[path = "../../guest/agent/resource.rs"]
mod resource;

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

const ENGLISH: &str = "en-US";

fn main() {
    println!("cargo:rerun-if-changed=Strings");
    println!("cargo:rerun-if-changed=src");
    let used = used();
    let english = catalog(ENGLISH);
    let mut languages: Vec<String> = fs::read_dir("Strings")
        .expect("Strings")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    languages.sort();
    let mut out = String::from("pub static CATALOGS: &[(&str, &[(&str, &str)])] = &[\n");
    for language in &languages {
        let catalog = catalog(language);
        let mut problems = Vec::new();
        for name in &used {
            match (catalog.get(name), english.get(name)) {
                (None, _) => problems.push(format!("no string named {name:?}")),
                (Some(text), Some(original)) if names(text) != names(original) => {
                    problems.push(format!("{name:?} has other placeholders than in English"));
                }
                _ => {}
            }
        }
        for name in catalog.keys().filter(|name| !used.contains(*name)) {
            problems.push(format!("{name:?} is used nowhere"));
        }
        assert!(
            problems.is_empty(),
            "Strings/{language}/Resources.resw:\n{}",
            problems.join("\n")
        );
        writeln!(out, "    ({language:?}, &[").unwrap();
        for (name, text) in &catalog {
            writeln!(out, "        ({name:?}, {text:?}),").unwrap();
        }
        out.push_str("    ]),\n");
    }
    out.push_str("];\n");
    fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("catalogs.rs"),
        out,
    )
    .unwrap();
    if env::var("TARGET").is_ok_and(|target| target.ends_with("windows-msvc")) {
        // Windows 10 lacks this library, which only an unpackaged app calls.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:api-ms-win-appmodel-runtime-l1-1-5.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
        resources();
    }
}

/// Thufur's icon, which the taskbar and Explorer show, and version
/// information.
fn resources() {
    const ICON: &str = "Assets/thufur.ico";
    println!("cargo:rerun-if-changed={ICON}");
    let mut resources = resource::Resources::default();
    resources.icons(&fs::read(ICON).expect("reading the icon"));
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let table = [
        ("FileDescription", "Thufur"),
        ("FileVersion", version.as_str()),
        ("LegalCopyright", "Copyright (c) 2026 Akarin."),
        ("OriginalFilename", "thufur-app.exe"),
        ("ProductName", "Thufur"),
        ("ProductVersion", version.as_str()),
    ];
    let parts = resource::parts(&version).expect("a dotted version");
    resources.version(parts, resource::Kind::App, &[(0x0409, &table)]);
    let path = Path::new(&env::var("OUT_DIR").unwrap()).join("thufur.res");
    fs::write(&path, resources.into_bytes()).expect("writing the resources");
    println!("cargo:rustc-link-arg-bins={}", path.display());
}

fn used() -> BTreeSet<String> {
    let mut sources = Vec::new();
    walk(Path::new("src"), &mut sources);
    let mut used = BTreeSet::new();
    for source in sources {
        let text = fs::read_to_string(&source).unwrap_or_else(|e| panic!("{source:?}: {e}"));
        for call in ["tr(", "tr_f("] {
            for (at, _) in text.match_indices(call) {
                let named = text[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                let rest = text[at + call.len()..].trim_start();
                if named || !rest.starts_with('"') {
                    continue;
                }
                let end = rest[1..].find('"').expect("unterminated name");
                used.insert(rest[1..=end].to_owned());
            }
        }
    }
    used
}

fn walk(folder: &Path, sources: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, sources);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(path);
        }
    }
}

fn catalog(language: &str) -> BTreeMap<String, String> {
    let path = format!("Strings/{language}/Resources.resw");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut catalog = BTreeMap::new();
    for element in text.split("<data ").skip(1) {
        let between = |start: &str, end: &str| {
            let (_, rest) = element.split_once(start)?;
            Some(unescape(rest.split_once(end)?.0))
        };
        let name = between("name=\"", "\"")
            .unwrap_or_else(|| panic!("{path}: a data element has no name"));
        let value =
            between("<value>", "</value>").unwrap_or_else(|| panic!("{path}: {name} has no value"));
        assert!(!value.is_empty(), "{path}: {name} is empty");
        assert!(
            catalog.insert(name.clone(), value).is_none(),
            "{path}: {name} is there twice"
        );
    }
    catalog
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn names(text: &str) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        rest = &rest[open + 1..];
        if let Some(close) = rest.find('}') {
            names.insert(&rest[..close]);
            rest = &rest[close + 1..];
        }
    }
    names
}
