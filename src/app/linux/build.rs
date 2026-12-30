//! Embeds `po/*.po` catalogs as sorted tables and fails the build on missing,
//! fuzzy, unused, or placeholder-mismatched messages. Context messages use
//! gettext's `context\x04msgid` key.
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

const CALLS: [&str; 2] = ["gettext(", "gettext_f("];

fn main() {
    println!("cargo:rerun-if-changed=po");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=data");
    let used = used();
    let mut out = String::from("pub static CATALOGS: &[(&str, &[(&str, &str)])] = &[\n");
    for language in lines("po/LINGUAS") {
        let path = format!("po/{language}.po");
        let catalog = catalog(&path);
        let mut problems = Vec::new();
        for id in &used {
            match catalog.get(id) {
                None => problems.push(format!("no translation of {id:?}")),
                Some(text) if names(text) != names(id) => {
                    problems.push(format!("{text:?} has other placeholders than {id:?}"));
                }
                Some(_) => {}
            }
        }
        for id in catalog.keys().filter(|id| !used.contains(*id)) {
            problems.push(format!("{id:?} is used nowhere"));
        }
        assert!(problems.is_empty(), "{path}:\n{}", problems.join("\n"));
        writeln!(out, "    ({language:?}, &[").unwrap();
        for (id, text) in &catalog {
            writeln!(out, "        ({id:?}, {text:?}),").unwrap();
        }
        out.push_str("    ]),\n");
    }
    out.push_str("];\n");
    fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("catalogs.rs"),
        out,
    )
    .unwrap();
}

fn lines(path: &str) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// Validates that `po/POTFILES.in` (also read by `xgettext`) matches the exact
/// set of translating sources.
fn used() -> BTreeSet<String> {
    let listed: BTreeSet<PathBuf> = lines("po/POTFILES.in").iter().map(PathBuf::from).collect();
    let mut sources = Vec::new();
    walk(Path::new("src"), &mut sources);
    sources.extend(
        listed
            .iter()
            .filter(|path| !path.starts_with("src"))
            .cloned(),
    );
    let mut used = BTreeSet::new();
    let mut translating = BTreeSet::new();
    for source in sources {
        let text = fs::read_to_string(&source).unwrap_or_else(|e| panic!("{source:?}: {e}"));
        let mut own = BTreeSet::new();
        let name = source.to_string_lossy();
        if name.ends_with(".desktop.in") {
            desktop(&text, &mut own);
        } else if name.ends_with(".metainfo.xml.in") {
            metainfo(&text, &mut own);
        } else {
            literals(&text, &mut own);
        }
        if !own.is_empty() {
            translating.insert(source);
        }
        used.append(&mut own);
    }
    assert_eq!(
        listed, translating,
        "po/POTFILES.in must list the sources that translate"
    );
    used
}

/// The keys of a desktop entry that `msgfmt --desktop` translates.
fn desktop(text: &str, used: &mut BTreeSet<String>) {
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=')
            && matches!(key, "Name" | "GenericName" | "Comment" | "Keywords")
        {
            used.insert(value.to_owned());
        }
    }
}

/// The elements of a metainfo file that `msgfmt --xml` translates, each on
/// a line of its own; one marked `translate="no"` stays as it is.
fn metainfo(text: &str, used: &mut BTreeSet<String>) {
    for line in text.lines().map(str::trim) {
        for tag in ["name", "summary", "p", "li", "caption"] {
            if let Some(inner) = line
                .strip_prefix(&format!("<{tag}>"))
                .and_then(|rest| rest.strip_suffix(&format!("</{tag}>")))
            {
                used.insert(inner.to_owned());
            }
        }
    }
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

/// Ignores calls whose first argument is not a string literal (e.g. `gettext`'s
/// own definition).
fn literals(text: &str, used: &mut BTreeSet<String>) {
    for call in CALLS.into_iter().chain(["pgettext("]) {
        for (at, _) in text.match_indices(call) {
            let named = text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let Some((message, rest)) = literal(&text[at + call.len()..]).filter(|_| !named) else {
                continue;
            };
            if call == "pgettext(" {
                let rest = rest
                    .trim_start()
                    .strip_prefix(',')
                    .expect("pgettext takes a message");
                let (text, _) = literal(rest).expect("pgettext takes a literal message");
                used.insert(format!("{message}\u{4}{text}"));
            } else {
                used.insert(message);
            }
        }
    }
}

fn literal(text: &str) -> Option<(String, &str)> {
    let rest = text.trim_start().strip_prefix('"')?;
    let mut message = String::new();
    let mut characters = rest.char_indices();
    loop {
        match characters.next().expect("unterminated message") {
            (at, '"') => return Some((message, &rest[at + 1..])),
            (_, '\\') => message.push(escaped(characters.next().unwrap().1)),
            (_, c) => message.push(c),
        }
    }
}

fn escaped(c: char) -> char {
    match c {
        'n' => '\n',
        't' => '\t',
        '"' | '\\' | '\'' => c,
        _ => panic!("unsupported escape \\{c} in a message"),
    }
}

fn catalog(path: &str) -> BTreeMap<String, String> {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut catalog = BTreeMap::new();
    for entry in text.split("\n\n") {
        let (mut context, mut id, mut text, mut fuzzy) = (None, None::<String>, None, false);
        let mut field: Option<&mut Option<String>> = None;
        for line in entry.lines().map(str::trim) {
            if let Some(flags) = line.strip_prefix("#,") {
                fuzzy |= flags.split(',').any(|flag| flag.trim() == "fuzzy");
            } else if line.starts_with('#') || line.is_empty() {
            } else if let Some(value) = line.strip_prefix("msgctxt ") {
                context = Some(quoted(value, path));
                field = Some(&mut context);
            } else if let Some(value) = line.strip_prefix("msgid ") {
                id = Some(quoted(value, path));
                field = Some(&mut id);
            } else if let Some(value) = line.strip_prefix("msgstr ") {
                text = Some(quoted(value, path));
                field = Some(&mut text);
            } else if line.starts_with('"') {
                let value = quoted(line, path);
                field
                    .as_mut()
                    .and_then(|field| field.as_mut())
                    .unwrap_or_else(|| panic!("{path}: a string continues nothing"))
                    .push_str(&value);
            } else {
                panic!("{path}: unsupported line {line:?}; plurals are not read");
            }
        }
        let id = match context {
            Some(context) => id.map(|id| format!("{context}\u{4}{id}")),
            None => id,
        };
        if let (Some(id), Some(text)) = (id, text)
            && !id.is_empty()
            && !text.is_empty()
            && !fuzzy
        {
            assert!(
                catalog.insert(id.clone(), text).is_none(),
                "{path}: {id:?} is translated twice"
            );
        }
    }
    catalog
}

fn quoted(value: &str, path: &str) -> String {
    let inner = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or_else(|| panic!("{path}: {value} is not a string"));
    let mut text = String::new();
    let mut characters = inner.chars();
    while let Some(c) = characters.next() {
        text.push(if c == '\\' {
            escaped(characters.next().unwrap())
        } else {
            c
        });
    }
    text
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
