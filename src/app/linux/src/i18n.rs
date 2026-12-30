use gtk::glib;
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/catalogs.rs"));

type Catalog = &'static [(&'static str, &'static str)];

static CATALOG: OnceLock<Option<Catalog>> = OnceLock::new();

pub fn gettext(message: &'static str) -> &'static str {
    let Some(catalog) = *CATALOG.get_or_init(catalog) else {
        return message;
    };
    catalog
        .binary_search_by_key(&message, |&(id, _)| id)
        .map_or(message, |at| catalog[at].1)
}

pub fn pgettext(context: &'static str, message: &'static str) -> &'static str {
    let key = format!("{context}\u{4}{message}");
    let Some(catalog) = *CATALOG.get_or_init(catalog) else {
        return message;
    };
    catalog
        .binary_search_by_key(&key.as_str(), |&(id, _)| id)
        .map_or(message, |at| catalog[at].1)
}

pub fn gettext_f(message: &'static str, values: &[(&str, &str)]) -> String {
    fill(gettext(message), values)
}

/// Fills in one pass, so a value that holds a `{name}` stays as it is.
fn fill(text: &str, values: &[(&str, &str)]) -> String {
    let mut filled = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        filled.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let value = after.find('}').and_then(|close| {
            let name = &after[..close];
            let (_, value) = values.iter().find(|(key, _)| *key == name)?;
            Some((value, close))
        });
        if let Some((value, close)) = value {
            filled.push_str(value);
            rest = &after[close + 1..];
        } else {
            filled.push('{');
            rest = after;
        }
    }
    filled.push_str(rest);
    filled
}

fn catalog() -> Option<Catalog> {
    for name in glib::language_names() {
        let name = name.as_str().split(['.', '@']).next().unwrap_or_default();
        if matches!(name, "C" | "POSIX" | "en") || name.starts_with("en_") {
            return None;
        }
        // Hong Kong and Macau read Traditional Chinese, Singapore Simplified.
        let name = match name {
            "zh_HK" | "zh_MO" => "zh_TW",
            "zh" | "zh_SG" => "zh_CN",
            name => name,
        };
        if let Some((_, catalog)) = CATALOGS.iter().find(|(language, _)| *language == name) {
            return Some(catalog);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn values_fill_once() {
        let values = [("name", "{kind}"), ("kind", "ARM64")];
        assert_eq!(
            super::fill("{name} ({kind}) {x}", &values),
            "{kind} (ARM64) {x}"
        );
    }
}
