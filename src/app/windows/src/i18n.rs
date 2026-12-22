use std::sync::OnceLock;
use windows::Globalization::ApplicationLanguages;

include!(concat!(env!("OUT_DIR"), "/catalogs.rs"));

const ENGLISH: &str = "en-US";

pub fn tr(name: &'static str) -> &'static str {
    let lookup = |language: &str| {
        let (_, catalog) = CATALOGS.iter().find(|(tag, _)| *tag == language)?;
        let index = catalog.binary_search_by_key(&name, |(name, _)| name).ok()?;
        Some(catalog[index].1)
    };
    lookup(language())
        .or_else(|| lookup(ENGLISH))
        .unwrap_or(name)
}

/// `{app}` is the app's name in every string, so that it is written once.
pub fn tr_f(name: &'static str, values: &[(&str, &str)]) -> String {
    let mut text = tr(name).to_owned();
    for (key, value) in [("app", tr("AppName"))].iter().chain(values) {
        text = text.replace(&format!("{{{key}}}"), value);
    }
    text
}

fn language() -> &'static str {
    static LANGUAGE: OnceLock<&'static str> = OnceLock::new();
    LANGUAGE.get_or_init(|| {
        preferred()
            .iter()
            .find_map(|tag| matching(tag))
            .unwrap_or(ENGLISH)
    })
}

fn matching(tag: &str) -> Option<&'static str> {
    let tag = tag.to_ascii_lowercase();
    let mut parts = tag.split('-');
    let found = match parts.next()? {
        "zh" => match parts.next() {
            Some("hant" | "tw" | "hk" | "mo") => "zh-Hant",
            _ => "zh-Hans",
        },
        "ja" => "ja-JP",
        "en" => ENGLISH,
        _ => return None,
    };
    CATALOGS
        .iter()
        .any(|(language, _)| *language == found)
        .then_some(found)
}

fn preferred() -> Vec<String> {
    let languages = ApplicationLanguages::Languages();
    languages.map_or_else(
        |_| Vec::new(),
        |tags| tags.into_iter().map(|tag| tag.to_string()).collect(),
    )
}
