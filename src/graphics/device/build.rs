use std::{env, fmt::Write as _, fs, path::Path};

fn main() {
    let out = env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=trace-events");
    let events = fs::read_to_string("trace-events").unwrap();
    let path = Path::new(&out).join("trace.rs");
    let source = rust_trace(&events);
    if fs::read_to_string(&path).ok().as_deref() != Some(source.as_str()) {
        fs::write(path, source).unwrap();
    }
}

fn rust_trace(events: &str) -> String {
    let events: Vec<_> = events
        .lines()
        .filter(|line| line.starts_with(|c: char| c.is_ascii_lowercase()))
        .collect();
    let names: Vec<_> = events
        .iter()
        .map(|line| line.split_once('(').unwrap().0.trim())
        .collect();
    let mut source = format!(
        "use std::{{ffi::CStr, sync::atomic::{{AtomicBool, Ordering}}}};\n\n\
         static ON: [AtomicBool; {count}] = [const {{ AtomicBool::new(false) }}; {count}];\n\
         const NAMES: [&str; {count}] = {names:?};\n\n\
         /// Switches the events a comma-separated list names; a trailing `*`\n\
         /// matches a prefix.\n\
         pub fn set(patterns: &str, enable: bool) {{\n    \
         for pattern in patterns.split(',').filter(|pattern| !pattern.is_empty()) {{\n        \
         let (stem, prefix) = pattern.strip_suffix('*').map_or((pattern, false), |stem| (stem, true));\n        \
         for (name, on) in NAMES.iter().zip(&ON) {{\n            \
         if *name == stem || prefix && name.starts_with(stem) {{\n                \
         on.store(enable, Ordering::Relaxed);\n            }}\n        }}\n    }}\n}}\n\n",
        count = names.len(),
    );
    for (index, line) in events.iter().enumerate() {
        let (name, rest) = line.split_once('(').unwrap();
        let name = name.trim();
        let (arguments, format) = rest.split_once(')').unwrap();
        let (format, reported) = match format.split_once(" => ") {
            Some((format, reported)) => (format, Some(reported)),
            None => (format, None),
        };
        let mut parameters = String::new();
        let mut values = Vec::new();
        let mut reason = None;
        for (position, argument) in arguments
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty() && *a != "void")
            .enumerate()
        {
            let kind = match argument.rsplit_once([' ', '*']).unwrap().0.trim() {
                "uint32_t" | "unsigned int" => "u32",
                "uint64_t" => "u64",
                "int" => "i32",
                "int64_t" => "i64",
                "bool" => "bool",
                "const char" => "&CStr",
                other => panic!("trace argument {other}"),
            };
            if argument.ends_with("*reason") {
                reason = Some(position);
            }
            write!(parameters, "a{position}: {kind}, ").unwrap();
            values.push(match kind {
                "bool" => format!("i32::from(a{position})"),
                "&CStr" => format!("a{position}.to_string_lossy()"),
                _ => format!("a{position}"),
            });
        }
        let format = rust_format(format.trim());
        let values: String = values.iter().map(|value| format!(", {value}")).collect();
        writeln!(
            source,
            "/// Whether `{name}` prints.\n\
             pub fn tracing_{name}() -> bool {{\n    \
             ON[{index}].load(Ordering::Relaxed)\n}}\n"
        )
        .unwrap();
        let body = match reported {
            None => format!(
                "    if tracing_{name}() {{\n        \
                 eprintln!(\"@{{}} {name} {format}\", crate::base::trace_clock(){values});\n    }}\n"
            ),
            Some(reported) => {
                let (severity, message) = reported.split_once(' ').unwrap();
                let severity = match severity {
                    "error" => "Error",
                    "warning" => "Warning",
                    other => panic!("trace report severity {other}"),
                };
                let message = message.trim_matches('"');
                let message = match reason {
                    Some(at) => format!("format!(\"{message}: {{}}\", a{at}.to_string_lossy())"),
                    None => format!("\"{message}\""),
                };
                format!(
                    "    let text = format!(\"{format}\"{values});\n    \
                     if tracing_{name}() {{\n        \
                     eprintln!(\"@{{}} {name} {{text}}\", crate::base::trace_clock());\n    }}\n    \
                     crate::report::report(\n        \
                     crate::report::Severity::{severity},\n        \
                     {message},\n        \
                     Some(text),\n    );\n"
                )
            }
        };
        writeln!(
            source,
            "#[allow(clippy::too_many_arguments)]\n\
             pub fn trace_{name}({parameters}) {{\n{body}}}\n"
        )
        .unwrap();
    }
    source
}

fn rust_format(format_source: &str) -> String {
    let mut format = String::new();
    for (index, part) in format_source.split('"').enumerate() {
        if index % 2 == 1 {
            format.push_str(part);
        } else {
            for token in part.split_whitespace() {
                format.push_str(match token {
                    "PRIx64" => "x",
                    "PRIu64" => "u",
                    "PRId64" => "d",
                    other => panic!("trace format token {other}"),
                });
            }
        }
    }
    let format = format.replace('{', "{{").replace('}', "}}");
    let mut output = String::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            output.push(c);
            continue;
        }
        let mut spec = String::new();
        while let Some(&next) = chars.peek() {
            chars.next();
            if next.is_ascii_alphabetic() && !matches!(next, 'l') {
                spec.push(next);
                break;
            }
            spec.push(next);
        }
        let flags: String = spec.chars().filter(|c| !c.is_ascii_alphabetic()).collect();
        match spec.chars().last() {
            Some('x') => write!(output, "{{:{flags}x}}").unwrap(),
            Some('%') => output.push('%'),
            _ => write!(output, "{{:{flags}}}").unwrap(),
        }
    }
    output
}
