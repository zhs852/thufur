//! Extracts one entry point and its reachable helpers so Metal compiles only
//! what that entry point uses instead of every stage variant in the source.
use std::collections::{HashMap, HashSet};

/// The image types a helper's signature can ask for. An overload over one is
/// reached only by a source that names the type somewhere else.
const IMAGES: [&str; 16] = [
    "texture1d",
    "texture1d_array",
    "texture2d",
    "texture2d_array",
    "texture2d_ms",
    "texture2d_ms_array",
    "texture3d",
    "texturecube",
    "texturecube_array",
    "texture_buffer",
    "depth2d",
    "depth2d_array",
    "depth2d_ms",
    "depth2d_ms_array",
    "depthcube",
    "depthcube_array",
];

enum Kind {
    Fixed,
    Entry,
    Named,
}

struct Item<'a> {
    text: &'a str,
    /// The text without its comments.
    code: String,
    kind: Kind,
    name: &'a str,
    images: Vec<&'static str>,
}

fn identifiers(code: &str) -> impl Iterator<Item = &str> {
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty() && !word.as_bytes()[0].is_ascii_digit())
}

/// Returns `None` if braces do not balance (e.g. a directive inside a body).
fn split(source: &str) -> Option<Vec<(&str, String)>> {
    let mut items = Vec::new();
    let (mut start, mut at, mut depth) = (0, 0, 0i32);
    let (mut code, mut commented, mut continued) = (String::new(), false, false);
    for line in source.split_inclusive('\n') {
        let before = code.len();
        let mut rest = line;
        while !rest.is_empty() {
            if commented {
                let Some(end) = rest.find("*/") else { break };
                rest = &rest[end + 2..];
                commented = false;
            } else {
                let stop = [rest.find("//"), rest.find("/*")]
                    .into_iter()
                    .flatten()
                    .min();
                code.push_str(&rest[..stop.unwrap_or(rest.len())]);
                match stop {
                    Some(stop) if rest[stop..].starts_with("/*") => {
                        commented = true;
                        rest = &rest[stop + 2..];
                    }
                    _ => break,
                }
            }
        }
        code.push('\n');
        at += line.len();
        let written = code[before..].trim();
        // A directive is a declaration of its own, and its braces are not
        // the source's.
        let directive = continued || (depth == 0 && written.starts_with('#'));
        continued = directive && written.ends_with('\\');
        if !directive {
            for c in written.chars() {
                depth += i32::from(c == '{') - i32::from(c == '}');
            }
        }
        let ends = if directive {
            !continued
        } else {
            depth == 0 && (written.ends_with('}') || written.ends_with(';'))
        };
        if ends && !commented {
            items.push((&source[start..at], std::mem::take(&mut code)));
            start = at;
        }
    }
    if depth != 0 || commented {
        return None;
    }
    if start < source.len() {
        items.push((&source[start..], code));
    }
    Some(items)
}

fn bare(mut code: &str) -> &str {
    loop {
        code = code.trim_start();
        let skipped = if code.starts_with("template") {
            let mut depth = 0;
            code.char_indices()
                .find(|&(_, c)| {
                    depth += i32::from(c == '<') - i32::from(c == '>');
                    c == '>' && depth == 0
                })
                .map(|(end, _)| end + 1)
        } else if code.starts_with("[[") {
            code.find("]]").map(|end| end + 2)
        } else if code.starts_with("__attribute__") {
            code.find("))").map(|end| end + 2)
        } else {
            ["static ", "inline "]
                .into_iter()
                .find(|word| code.starts_with(word))
                .map(str::len)
        };
        match skipped {
            Some(skipped) => code = &code[skipped..],
            None => return code,
        }
    }
}

fn classify<'a>(text: &'a str, code: String) -> Item<'a> {
    let head = bare(&code);
    let word = head
        .split(|c: char| c.is_whitespace() || c == '(' || c == '{')
        .next()
        .unwrap_or("");
    // The name is in the item's own text, where it outlives the stripped copy.
    let named = |name: &str| text.find(name).map(|at| &text[at..at + name.len()]);
    let body = head.trim_end().ends_with('}');
    let (kind, name, images) = match word {
        "fragment" | "vertex" | "kernel" => (Kind::Entry, callee(head), Vec::new()),
        "struct" | "class" | "union" | "enum" if head.trim_end().ends_with("};") => {
            let name = head[word.len()..]
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .find(|part| !part.is_empty());
            (Kind::Named, name, Vec::new())
        }
        "typedef" | "using" | "constant" | "namespace" | "extern" => {
            (Kind::Fixed, None, Vec::new())
        }
        _ if body && !head.starts_with('#') => {
            let open = head.find('(');
            let images = open
                .and_then(|open| {
                    let mut depth = 0;
                    head[open..]
                        .char_indices()
                        .find(|&(_, c)| {
                            depth += i32::from(c == '(') - i32::from(c == ')');
                            depth == 0
                        })
                        .map(|(close, _)| &head[open..open + close])
                })
                .map(|parameters| {
                    IMAGES
                        .into_iter()
                        .filter(|image| identifiers(parameters).any(|word| word == *image))
                        .collect()
                })
                .unwrap_or_default();
            (Kind::Named, callee(head), images)
        }
        _ => (Kind::Fixed, None, Vec::new()),
    };
    match name.and_then(named) {
        Some(name) => Item {
            text,
            code,
            kind,
            name,
            images,
        },
        None => Item {
            text,
            code,
            kind: Kind::Fixed,
            name: "",
            images: Vec::new(),
        },
    }
}

fn callee(head: &str) -> Option<&str> {
    let open = head.find('(')?;
    let before = head[..open].trim_end();
    let start = before
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(0, |at| at + 1);
    (start < before.len()).then(|| &before[start..])
}

/// Returns `source` unchanged if it cannot be split.
pub fn entry(source: &str, entry: &str) -> String {
    let Some(parts) = split(source) else {
        return source.to_owned();
    };
    let items: Vec<Item> = parts
        .into_iter()
        .map(|(text, code)| classify(text, code))
        .collect();
    let mut named: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, item) in items.iter().enumerate() {
        if matches!(item.kind, Kind::Named) {
            named.entry(item.name).or_default().push(at);
        }
    }
    let mut kept = vec![false; items.len()];
    let mut work: Vec<usize> = Vec::new();
    for (at, item) in items.iter().enumerate() {
        kept[at] = match item.kind {
            Kind::Fixed => true,
            Kind::Entry => item.name == entry,
            Kind::Named => false,
        };
        if kept[at] {
            work.push(at);
        }
    }
    // Overloads named before a kept declaration named their image type.
    let mut waiting: Vec<usize> = Vec::new();
    let mut images: HashSet<&str> = HashSet::new();
    while let Some(at) = work.pop() {
        let mut grew = false;
        for word in identifiers(&items[at].code) {
            if IMAGES.contains(&word) {
                grew |= images.insert(word);
            }
            for &target in named.get(word).map_or(&[][..], Vec::as_slice) {
                if !kept[target] && !waiting.contains(&target) {
                    waiting.push(target);
                    grew = true;
                }
            }
        }
        if grew {
            waiting.retain(|&target| {
                let reached = items[target]
                    .images
                    .iter()
                    .all(|image| images.contains(image));
                if reached {
                    kept[target] = true;
                    work.push(target);
                }
                !reached
            });
        }
    }
    items
        .iter()
        .zip(&kept)
        .filter(|&(_, &kept)| kept)
        .map(|(item, _)| item.text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::entry;

    const SOURCE: &str = "#include <metal_stdlib>
using namespace metal;
// Reads a texel.
float4 read(texture2d<float> image, uint2 at)
{
    return image.read(at); // }
}
float4 read(texture3d<float> image, uint3 at)
{
    return image.read(at);
}
/* Unused { by the first entry. */
__attribute__((noinline)) static float4 tint(float4 color) { return color * 0.5f; }
template <typename Image>
float4 fetch(Image image, uint2 at)
{
    return read(image, at);
}
struct Output {
    float4 color [[color(0)]];
};
struct Other { float4 color [[color(0)]]; };
#define TWICE(x) \\
    ((x) * 2.0f)
constant bool flag [[function_constant(0)]];
fragment Output first(float4 position [[position]], texture2d<float> image [[texture(0)]])
{
    return {TWICE(fetch(image, uint2(position.xy)))};
}
[[early_fragment_tests]] fragment Other second(float4 position [[position]])
{
    return {tint(position)};
}
";

    #[test]
    fn an_entry_keeps_what_it_reaches_and_drops_the_rest() {
        let pruned = entry(SOURCE, "first");
        assert!(pruned.contains("fragment Output first("));
        assert!(pruned.contains("float4 fetch(Image image"));
        assert!(pruned.contains("float4 read(texture2d<float> image"));
        assert!(pruned.contains("// Reads a texel."));
        assert!(pruned.contains("#define TWICE(x) \\\n    ((x) * 2.0f)"));
        assert!(pruned.contains("constant bool flag"));
        assert!(pruned.starts_with("#include <metal_stdlib>\nusing namespace metal;\n"));
        assert!(!pruned.contains("second"));
        assert!(!pruned.contains("tint"));
        assert!(!pruned.contains("struct Other"));
        // An overload over an image type nothing kept names.
        assert!(!pruned.contains("texture3d"));
        let other = entry(SOURCE, "second");
        assert!(other.contains("tint(float4 color)"));
        assert!(other.contains("struct Other"));
        assert!(!other.contains("fetch"));
        assert!(!other.contains("struct Output"));
    }
}
