use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/text.rs"));

/// A language the agent speaks, in the order of [`Text`]'s strings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    English,
    SimplifiedChinese,
    TraditionalChinese,
    Japanese,
}

impl Text {
    pub fn get(self) -> &'static str {
        self.strings()[language() as usize]
    }

    pub fn with(self, arguments: &[&str]) -> String {
        format(self.get(), arguments)
    }
}

fn format(template: &str, arguments: &[&str]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut next = 0;
    let mut rest = template;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let index = match (&rest[..digits], &rest[digits..]) {
            ("", after) if after.starts_with('@') => {
                rest = &after[1..];
                next += 1;
                next - 1
            }
            (number, after) if !number.is_empty() && after.starts_with("$@") => {
                rest = &after[2..];
                number.parse::<usize>().unwrap_or(0).wrapping_sub(1)
            }
            _ => {
                out.push('%');
                rest = rest.strip_prefix('%').unwrap_or(rest);
                continue;
            }
        };
        out.push_str(arguments.get(index).copied().unwrap_or_default());
    }
    out.push_str(rest);
    out
}

pub fn choose<'a>(preferred: impl IntoIterator<Item = &'a str>) -> Language {
    for tag in preferred {
        let tag = tag.split(['.', '@']).next().unwrap_or_default();
        let tag = tag.replace('_', "-").to_ascii_lowercase();
        let mut parts = tag.split('-');
        match parts.next() {
            Some("en") => return Language::English,
            Some("zh") if parts.any(|part| matches!(part, "hant" | "tw" | "hk" | "mo")) => {
                return Language::TraditionalChinese;
            }
            Some("zh") => return Language::SimplifiedChinese,
            Some("ja") => return Language::Japanese,
            _ => {}
        }
    }
    Language::English
}

fn language() -> Language {
    static LANGUAGE: OnceLock<Language> = OnceLock::new();
    *LANGUAGE.get_or_init(|| {
        let preferred = preferred();
        choose(preferred.iter().map(String::as_str))
    })
}

#[cfg(windows)]
fn preferred() -> Vec<String> {
    crate::windows::languages()
}

#[cfg(not(windows))]
fn preferred() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_first_language_spoken() {
        assert_eq!(choose(["zh-CN", "en-US"]), Language::SimplifiedChinese);
        assert_eq!(choose(["zh_CN.UTF-8"]), Language::SimplifiedChinese);
        assert_eq!(choose(["zh-Hans-SG"]), Language::SimplifiedChinese);
        assert_eq!(
            choose(["fr-FR", "zh-TW", "zh-CN"]),
            Language::TraditionalChinese
        );
        assert_eq!(choose(["zh-Hant-TW"]), Language::TraditionalChinese);
        assert_eq!(choose(["zh_HK.UTF-8"]), Language::TraditionalChinese);
        assert_eq!(choose(["zh-MO"]), Language::TraditionalChinese);
        assert_eq!(choose(["ja-JP", "en-US"]), Language::Japanese);
        assert_eq!(choose(["ja_JP.UTF-8"]), Language::Japanese);
        assert_eq!(choose(["C"]), Language::English);
        assert_eq!(choose([]), Language::English);
    }
}
