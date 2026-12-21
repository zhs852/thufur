//! A Windows agent carries a manifest that runs it as its caller, since
//! Windows otherwise elevates an x86 program named `setup.exe` before it can
//! ask its question; Thufur's icon, which Explorer shows beside the shared
//! folder; and version information naming Thufur Tools' version. Its Cloud
//! Files, Direct3D 11 and driver installation libraries load when first
//! called, since Windows before 10 lacks some of their functions, which the
//! agent then does not call.
use std::{env, fmt::Write, fs, path::Path};

// The drivers' kinds are the driver builder's.
#[allow(dead_code)]
mod resource;

/// The app's languages, in the order of `text::Language`.
const LANGUAGES: [(&str, u16); 4] = [
    ("en", 0x0409),
    ("zh-Hans", 0x0804),
    ("zh-Hant", 0x0404),
    ("ja", 0x0411),
];

fn main() {
    let source = "Localizable.xcstrings";
    println!("cargo:rerun-if-changed={source}");
    let catalog: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(source).expect("reading the strings"))
            .expect("the strings are JSON");
    let strings = catalog["strings"].as_object().expect("a strings table");
    let localized = |key: &str| -> Vec<&str> {
        LANGUAGES
            .iter()
            .map(|(language, _)| {
                let value = &strings[key]["localizations"][language]["stringUnit"]["value"];
                value
                    .as_str()
                    .unwrap_or_else(|| panic!("{key} has no {language}"))
            })
            .collect()
    };
    if env::var("TARGET").is_ok_and(|target| target.ends_with("windows-msvc")) {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:level='asInvoker' uiAccess='false'");
        // Common Controls 6, for the installer's task dialogs.
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
        for library in ["cldapi.dll", "d3d11.dll", "newdev.dll"] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{library}");
        }
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
        const ICON: &str = "../../app/windows/Assets/thufur.ico";
        println!("cargo:rerun-if-changed={ICON}");
        let mut resources = resource::Resources::default();
        resources.icons(&fs::read(ICON).expect("reading the icon"));
        let version = thufur_guest_protocol::AGENT_VERSION;
        let parts = resource::parts(version).expect("a dotted version");
        let names = localized("productName");
        let tables: Vec<Vec<(&str, &str)>> = names
            .iter()
            .map(|name| {
                vec![
                    ("FileDescription", *name),
                    ("FileVersion", version),
                    ("LegalCopyright", "Copyright (c) 2026 Akarin."),
                    ("OriginalFilename", "thufur-agent.exe"),
                    ("ProductName", *name),
                    ("ProductVersion", version),
                ]
            })
            .collect();
        let languages: Vec<resource::Strings> = LANGUAGES
            .iter()
            .zip(&tables)
            .map(|((_, id), table)| (*id, table.as_slice()))
            .collect();
        resources.version(parts, resource::Kind::App, &languages);
        let path = Path::new(&env::var("OUT_DIR").unwrap()).join("thufur.res");
        fs::write(&path, resources.into_bytes()).expect("writing the resources");
        // The linker takes a compiled resource file as an input.
        println!("cargo:rustc-link-arg-bins={}", path.display());
    }
    let (mut variants, mut arms) = (String::new(), String::new());
    for key in strings.keys() {
        let mut name = key.clone();
        name[..1].make_ascii_uppercase();
        let values: Vec<String> = localized(key)
            .iter()
            .map(|value| format!("{value:?}"))
            .collect();
        writeln!(variants, "    {name},").unwrap();
        writeln!(arms, "            Self::{name} => [{}],", values.join(", ")).unwrap();
    }
    let code = format!(
        "/// A string the user sees, by its key in `Localizable.xcstrings`.\n\
         #[derive(Clone, Copy, Debug, Eq, PartialEq)]\n\
         #[allow(dead_code)] // Each system shows its own share.\n\
         pub enum Text {{\n{variants}}}\n\n\
         impl Text {{\n    \
         /// The string in each language, in [`Language`]'s order.\n    \
         const fn strings(self) -> [&'static str; {count}] {{\n        \
         match self {{\n{arms}        }}\n    }}\n}}\n",
        count = LANGUAGES.len(),
    );
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("text.rs");
    fs::write(out, code).expect("writing the table");
}
