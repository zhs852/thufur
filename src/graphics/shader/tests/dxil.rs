//! The guest driver's DXIL lowering, over DXC's output in its corpus, gives
//! tokens this crate validates and translates.
use thufur_dxil::container;

#[path = "../../../vmm/protocol/tests/support/random.rs"]
mod random;
#[path = "../../../driver/dxil/tests/corpus/shaders.rs"]
mod shaders;
use random::XorShift;

/// A root layout with one table per class over space 0, and the heaps
/// shader model 6.6 indexes, as the driver appends it.
const ROOT: [u32; 58] = {
    use thufur_driver_protocol::dx12::{HEAP_SPACE, ROOT_LAYOUT_MAGIC, source};
    let mut words = [0; 58];
    words[0] = ROOT_LAYOUT_MAGIC;
    words[1] = 8;
    let mut kind = 0;
    while kind < 4 {
        let table = [kind, 0, 0, 1 << 20, source::TABLE, kind, 0];
        let heap = [
            kind,
            HEAP_SPACE,
            0,
            u32::MAX,
            source::HEAP,
            (kind == 3) as u32,
            0,
        ];
        let mut at = 0;
        while at < 7 {
            words[2 + kind as usize * 7 + at] = table[at];
            words[30 + kind as usize * 7 + at] = heap[at];
            at += 1;
        }
        kind += 1;
    }
    words
};

fn corpus() -> impl Iterator<Item = (&'static str, &'static [u8], u32)> {
    shaders::CORPUS.iter().map(|&(name, bytes)| {
        let part = container::part(bytes, b"DXIL").unwrap().unwrap();
        // The device numbers stages with vertex first.
        let stage = match container::program(part).unwrap().kind {
            0 => 1,
            1 => 0,
            kind => kind,
        };
        (name, part, stage as u32)
    })
}

fn tokens(mut words: Vec<u32>) -> Vec<u8> {
    words.extend(ROOT);
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn lowered_dxil_translates() {
    let mut failures = Vec::new();
    for (name, part, stage) in corpus() {
        let translated = thufur_dxil::lower(part)
            .map_err(|e| format!("{e:?}"))
            .and_then(|words| {
                thufur_shader::metal::translate(&tokens(words), stage).map_err(|e| format!("{e:?}"))
            });
        if let Err(error) = translated {
            failures.push(format!("{name}: {error}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn damaged_programs_do_not_panic() {
    let mut random = XorShift(0x9e37_79b9_7f4a_7c15);
    for (_, part, stage) in corpus() {
        let code = tokens(thufur_dxil::lower(part).unwrap());
        for _ in 0..500 {
            let mut part = part.to_vec();
            let at = random.next() as usize % part.len();
            part[at] = random.next() as u8;
            let _ = thufur_dxil::lower(&part);

            let mut code = code.clone();
            let at = random.next() as usize % (code.len() / 4) * 4;
            let word = 1 << (random.next() % 32)
                ^ u32::from_le_bytes(code[at..at + 4].try_into().unwrap());
            code[at..at + 4].copy_from_slice(&word.to_le_bytes());
            let _ = thufur_shader::metal::translate(&code, stage);
        }
    }
}
