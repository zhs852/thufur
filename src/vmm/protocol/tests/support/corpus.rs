//! Locks wire encodings and enum variant order against fixtures in
//! `tests/formats/1` so field swaps or reordered variants fail even when round
//! trips pass. Set `THUFUR_WRITE_FIXTURES` only to append new lines/variants.
use serde::de::DeserializeOwned;
use std::{fmt::Debug, fs, path::Path};

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

pub fn variant(value: &dyn Debug) -> String {
    let name = format!("{value:?}");
    let end = name
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(name.len());
    name[..end].to_owned()
}

/// The variants of `T` by their place on the wire: each index whose value,
/// with zeros for its fields, decodes.
pub fn variants<T: DeserializeOwned + Debug>() -> Vec<String> {
    (0..128u8)
        .map_while(|index| {
            let mut bytes = [0; 256];
            bytes[0] = index;
            let (value, _) = postcard::take_from_bytes::<T>(&bytes).ok()?;
            Some(variant(&value))
        })
        .collect()
}

type Check = Box<dyn Fn(&[u8])>;

#[derive(Default)]
pub struct Corpus {
    lines: Vec<(String, String)>,
    checks: Vec<(String, Check)>,
}

impl Corpus {
    pub fn message(&mut self, label: &str, bytes: &[u8], check: impl Fn(&[u8]) + 'static) {
        let mut key = format!("message {label}");
        for repeat in 2.. {
            if self.lines.iter().all(|(other, _)| *other != key) {
                break;
            }
            key = format!("message {label}.{repeat}");
        }
        self.lines.push((key.clone(), hex(bytes)));
        self.checks.push((key, Box::new(check)));
    }

    pub fn variants<T: DeserializeOwned + Debug>(&mut self, name: &str) {
        self.lines
            .push((format!("enum {name}"), variants::<T>().join(" ")));
    }

    pub fn verify(&self, name: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../tests/formats/1")
            .join(name);
        if std::env::var_os("THUFUR_WRITE_FIXTURES").is_some() {
            let text: String = self
                .lines
                .iter()
                .map(|(key, value)| format!("{key} {value}\n"))
                .collect();
            fs::write(&path, text).unwrap();
        }
        let text = fs::read_to_string(&path).unwrap();
        let written: Vec<(&str, &str)> = text
            .lines()
            .map(|line| {
                let label = line
                    .match_indices(' ')
                    .nth(1)
                    .map_or(line.len(), |(at, _)| at);
                (&line[..label], line.get(label + 1..).unwrap_or(""))
            })
            .collect();
        let find = |key: &str| {
            let line = written.iter().find(|(other, _)| *other == key);
            line.map(|(_, value)| *value)
        };
        let rewrite = "add it with THUFUR_WRITE_FIXTURES=1, which must change no other line";
        for (key, value) in &self.lines {
            let Some(old) = find(key) else {
                panic!("{name} has no `{key}`: {rewrite}");
            };
            if key.starts_with("enum ") && old != value && value.starts_with(&format!("{old} ")) {
                panic!(
                    "`{key}` gained variants: give each a message in the corpus, then {rewrite}"
                );
            }
            assert_eq!(
                old, value,
                "`{key}` in {name} changed, which the other side of a first release would misread"
            );
        }
        for (key, _) in &written {
            assert!(
                self.lines.iter().any(|(other, _)| other == key),
                "{name} holds `{key}`, which the corpus no longer has"
            );
        }
        for (key, check) in &self.checks {
            check(&unhex(find(key).unwrap()));
        }
    }
}
