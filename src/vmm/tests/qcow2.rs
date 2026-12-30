#[path = "../protocol/tests/support/random.rs"]
mod random;
use random::XorShift;
use std::{collections::BTreeMap, path::PathBuf};
use thufur_vmm::block::{
    self, Block, Format,
    qcow2::{Layout, Qcow2},
};

const CHUNK: u64 = 64 << 10;

#[derive(Clone, Default)]
struct Model(BTreeMap<u64, Vec<u8>>);

impl Model {
    fn write(&mut self, image: &dyn Block, offset: u64, data: &[u8]) {
        image.write(offset, data).unwrap();
        let (mut at, mut rest) = (offset, data);
        while !rest.is_empty() {
            let within = (at % CHUNK) as usize;
            let (part, after) = rest.split_at(rest.len().min(CHUNK as usize - within));
            self.0
                .entry(at / CHUNK)
                .or_insert_with(|| vec![0; CHUNK as usize])[within..][..part.len()]
                .copy_from_slice(part);
            (at, rest) = (at + part.len() as u64, after);
        }
    }

    fn discard(&mut self, image: &dyn Block, chunk: u64, count: u64) {
        image.discard(chunk * CHUNK, count * CHUNK).unwrap();
        for chunk in chunk..chunk + count {
            self.0.remove(&chunk);
        }
    }

    fn check(&self, image: &dyn Block, unwritten: u64) {
        let mut read = vec![0; CHUNK as usize];
        for (&chunk, expected) in &self.0 {
            image.read(chunk * CHUNK, &mut read).unwrap();
            assert!(read == *expected, "chunk {chunk}");
        }
        image.read(unwritten, &mut read).unwrap();
        assert!(read.iter().all(|&byte| byte == 0));
    }
}

impl XorShift {
    fn scribble(&mut self, model: &mut Model, image: &dyn Block, bases: &[u64], span: u64) {
        for (round, &base) in bases.iter().enumerate() {
            let offset = base + self.next() % span;
            let len = (self.next() % (3 * CHUNK)) as usize + 1;
            let tag = self.next() as u8 ^ round as u8;
            let data: Vec<u8> = (0..len).map(|i| tag ^ (i as u8)).collect();
            model.write(image, offset, &data);
        }
    }
}

fn path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("thufur-qcow2-{}-{name}.qcow2", std::process::id()))
}

#[test]
fn contents_survive_reopening_discard_and_growth() {
    for (name, layout) in [
        ("extended", Layout::default()),
        (
            "standard",
            Layout {
                cluster_bits: 16,
                extended: false,
            },
        ),
    ] {
        let path = path(name);
        Qcow2::create(&path, 2 << 30, layout).unwrap();
        let (mut model, mut random) = (Model::default(), XorShift(0x2545_f491_4f6c_dd1d));
        let image = Qcow2::open(&path, false).unwrap();
        // Within the first and third L2 tables, crossing cluster boundaries.
        let bases: Vec<u64> = (0..64).map(|round| (round % 2) << 30).collect();
        random.scribble(&mut model, &image, &bases, 4 << 20);
        model.discard(&image, 1, 8);
        // Whole clusters and whole subclusters of unallocated space, which
        // go out as they came.
        model.write(&image, 256 << 20, &vec![0x5a; 2 * CHUNK as usize]);
        model.write(&image, (300 << 20) + 4096, &[0x3c; 8192]);
        // Writing where a discard freed clusters reuses them unflushed,
        // once 16 MiB of them wait.
        let len = std::fs::metadata(&path).unwrap().len();
        for _ in 0..384 {
            model.write(&image, 400 << 20, &[0x77; 4096]);
            model.discard(&image, (400 << 20) / CHUNK, 1);
        }
        let grown = std::fs::metadata(&path).unwrap().len() - len;
        assert!(grown <= (16 << 20) + 2 * CHUNK);
        model.check(&image, 512 << 20);
        image.flush().unwrap();
        drop(image);
        model.check(&Qcow2::open(&path, true).unwrap(), 512 << 20);
        let image = Qcow2::open(&path, false).unwrap();
        image.resize(3 << 30).unwrap();
        model.write(&image, (3 << 30) - 100, &[0xa5; 100]);
        drop(image);
        model.check(&Qcow2::open(&path, true).unwrap(), 512 << 20);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn snapshots_keep_their_contents() {
    // 512-byte clusters: the first refcount table covers 8 MiB.
    let (path, converted) = (path("snapshots"), path("converted"));
    let layout = Layout {
        cluster_bits: 9,
        extended: false,
    };
    Qcow2::create(&path, 64 << 20, layout).unwrap();
    let (mut model, mut random) = (Model::default(), XorShift(0x9e37_79b9_7f4a_7c15));
    let image = Qcow2::open(&path, false).unwrap();
    random.scribble(&mut model, &image, &[0; 128], 24 << 20);
    image.snapshot("first").unwrap();
    let first = model.clone();
    random.scribble(&mut model, &image, &[0; 64], 24 << 20);
    model.discard(&image, 4, 16);
    image.create_snapshot("second").unwrap();
    model.check(&image, 40 << 20);
    image.apply_snapshot("first").unwrap();
    first.check(&image, 40 << 20);
    image.delete_snapshot("first").unwrap();
    image.apply_snapshot("second").unwrap();
    image.delete_snapshot("second").unwrap();
    model.check(&image, 40 << 20);
    random.scribble(&mut model, &image, &[0; 16], 24 << 20);
    drop(image);
    let image = Qcow2::open(&path, true).unwrap();
    assert!(image.info().unwrap().snapshots.is_empty());
    model.check(&image, 40 << 20);
    block::convert(&image, &converted, Format::Qcow2, |_| ()).unwrap();
    model.check(&Qcow2::open(&converted, true).unwrap(), 40 << 20);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(converted).unwrap();
}
