//! Included by both the agent's `build.rs` and `script/windows/builder.rs`.

/// The icon group's resource id, which the agent names as `-1`.
pub const ICON: u16 = 1;

#[derive(Clone, Copy)]
pub enum Kind {
    App,
    Dll,
    DisplayDriver,
    NetworkDriver,
}

pub type Strings<'a> = (u16, &'a [(&'a str, &'a str)]);

/// A resource file, opening with the empty entry every one has.
pub struct Resources(Vec<u8>);

impl Default for Resources {
    fn default() -> Self {
        let mut resources = Self(Vec::new());
        resources.add(0, 0, 0, &[]);
        resources
    }
}

impl Resources {
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    fn add(&mut self, kind: u16, name: u16, flags: u16, data: &[u8]) {
        let out = &mut self.0;
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(32u32.to_le_bytes());
        for value in [0xffff, kind, 0xffff, name] {
            out.extend(value.to_le_bytes());
        }
        out.extend(0u32.to_le_bytes());
        out.extend(flags.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend([0; 8]);
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }

    pub fn icons(&mut self, ico: &[u8]) {
        const RT_ICON: u16 = 3;
        const RT_GROUP_ICON: u16 = 14;
        let word = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]);
        let dword = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap());
        let count = word(4);
        let mut group = [0, 1, count].map(u16::to_le_bytes).concat();
        for index in 0..count {
            let entry = 6 + 16 * index as usize;
            let (size, offset) = (dword(entry + 8), dword(entry + 12) as usize);
            let id = index + 1;
            self.add(RT_ICON, id, 0x1010, &ico[offset..offset + size as usize]);
            // The directory entry as the file has it, with the resource's id
            // in place of the image's offset.
            group.extend(&ico[entry..entry + 12]);
            group.extend(id.to_le_bytes());
        }
        self.add(RT_GROUP_ICON, ICON, 0x1030, &group);
    }

    pub fn version(&mut self, version: [u16; 4], kind: Kind, languages: &[Strings]) {
        const RT_VERSION: u16 = 16;
        const UNICODE: u16 = 1200;
        let [major, minor, build, revision] = version.map(u32::from);
        let (file_type, subtype) = match kind {
            Kind::App => (1, 0),
            Kind::Dll => (2, 0),
            Kind::DisplayDriver => (3, 4),
            Kind::NetworkDriver => (3, 6),
        };
        let mut fixed = Vec::new();
        for value in [
            0xfeef04bd,
            0x10000,
            major << 16 | minor,
            build << 16 | revision,
            major << 16 | minor,
            build << 16 | revision,
            0x3f,
            0,
            // VOS_NT_WINDOWS32
            0x40004,
            file_type,
            subtype,
            0,
            0,
        ] {
            fixed.extend(u32::to_le_bytes(value));
        }
        let tables = languages
            .iter()
            .map(|(language, strings)| {
                let strings: Vec<_> = strings
                    .iter()
                    .map(|(name, value)| block(name, Value::Text(value), &[]))
                    .collect();
                block(
                    &format!("{language:04X}{UNICODE:04X}"),
                    Value::None,
                    &strings,
                )
            })
            .collect::<Vec<_>>();
        let translations: Vec<u8> = languages
            .iter()
            .flat_map(|(language, _)| [*language, UNICODE])
            .flat_map(u16::to_le_bytes)
            .collect();
        let translation = block("Translation", Value::Binary(&translations), &[]);
        let info = block(
            "VS_VERSION_INFO",
            Value::Binary(&fixed),
            &[
                block("StringFileInfo", Value::None, &tables),
                block("VarFileInfo", Value::None, &[translation]),
            ],
        );
        self.add(RT_VERSION, 1, 0x30, &info);
    }
}

enum Value<'a> {
    None,
    Text(&'a str),
    Binary(&'a [u8]),
}

/// VS_VERSION_INFO block length excludes trailing alignment padding.
fn block(key: &str, value: Value, children: &[Vec<u8>]) -> Vec<u8> {
    let utf16 = |text: &str| -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    let (length, kind, bytes) = match value {
        Value::None => (0, 1, Vec::new()),
        Value::Text(text) => {
            let bytes = utf16(text);
            (bytes.len() / 2, 1, bytes)
        }
        Value::Binary(bytes) => (bytes.len(), 0, bytes.to_vec()),
    };
    let mut out = vec![0, 0];
    out.extend((length as u16).to_le_bytes());
    out.extend(u16::to_le_bytes(kind));
    out.extend(utf16(key));
    for part in [&bytes].into_iter().chain(children) {
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend(part);
    }
    let total = out.len() as u16;
    out[..2].copy_from_slice(&total.to_le_bytes());
    out
}

pub fn parts(version: &str) -> Option<[u16; 4]> {
    let mut parts = [0; 4];
    let mut numbers = version.trim().split('.');
    for (part, number) in parts.iter_mut().zip(numbers.by_ref()) {
        *part = number.parse().ok()?;
    }
    numbers.next().is_none().then_some(parts)
}
