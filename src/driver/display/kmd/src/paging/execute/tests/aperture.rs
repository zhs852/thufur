use super::*;
use crate::aperture::{Change, Table, bytes};
use core::sync::atomic::AtomicU64;

fn entries(sources: u32) -> Vec<AtomicU64> {
    (0..bytes(sources) / 4096)
        .map(|_| AtomicU64::new(0))
        .collect()
}

fn change(first: u64, count: u64, pages: &[u64], repeat: bool) -> Vec<u8> {
    let mut data = vec![0; 32 + pages.len() * 8 + 31];
    let n = Change::encode(first, count, pages.iter().copied(), repeat, &mut data).unwrap();
    data.truncate(n);
    data
}

fn prepare(input: &[u8], pending: &[Batch<'_>], table: Table) -> (Vec<u8>, Metadata, Vec<u8>) {
    let mut scratch = vec![0; TABLE_BYTES as usize * 2];
    let tables = Tables::new(
        |_, data: &mut [u8]| {
            data.fill(0);
            Ok(())
        },
        pending,
        &mut scratch,
        SEGMENT,
    )
    .unwrap()
    .with_aperture(table);
    let mut output = vec![0; input.len()];
    let mut journal = vec![0; input.len()];
    let mut metadata = Metadata::default();
    let compiled = compile(
        input,
        ENVIRONMENT,
        tables,
        &mut output,
        &mut metadata,
        &mut vec![0; PAGE_BYTES as usize],
        &mut journal,
    )
    .unwrap();
    output.truncate(compiled.bytes);
    journal.truncate(compiled.aperture_bytes);
    (output, metadata, journal)
}

fn tables_and_map(pages: &[u64]) -> Vec<u8> {
    let mut input = Vec::new();
    directory(&mut input, PAGE_BYTES * 2);
    update(
        &mut input,
        (0..32)
            .map(|i| Entry {
                page: if i < 16 {
                    Pte::Aperture {
                        address: i * 4096,
                        writable: true,
                    }
                } else {
                    Pte::Local {
                        address: PAGE_BYTES * 4 + (i - 16) * 4096,
                        writable: true,
                    }
                },
                pages64k: false,
            })
            .collect(),
        PAGE_BYTES * 2,
        0,
    );
    input.extend(change(0, pages.len() as u64, pages, false));
    input
}

#[test]
fn queued_aperture_mappings_prepare_noncontiguous_dma_and_unmap_to_dummy() {
    let entries = entries(1);
    let table = Table::new(&entries);
    let pages: Vec<_> = (0..16).map(|i| 0x100 + i * 3).collect();
    let (first, first_marks, map) = prepare(&tables_and_map(&pages), &[], table);
    let first_batch = Batch::new(&first, &first_marks, &map, SEGMENT).unwrap();
    let unmap = change(1, 2, &[0x777], true);
    let (second, second_marks, dummy) = prepare(&unmap, &[first_batch], table);
    let pending = [
        first_batch,
        Batch::new(&second, &second_marks, &dummy, SEGMENT).unwrap(),
    ];
    assert_eq!(table.address(0, &[]), Err(Error::Invalid));
    let mut scratch = vec![0; TABLE_BYTES as usize * 2];
    let mut tables = Tables::new(
        |_, data: &mut [u8]| {
            data.fill(0);
            Ok(())
        },
        &pending,
        &mut scratch,
        SEGMENT,
    )
    .unwrap()
    .with_aperture(table);
    let mut actual = vec![0; 8198];
    let mut reads = Vec::new();
    tables
        .copy_dma(
            Root {
                address: 0,
                entries: 1,
            },
            4093,
            &mut actual,
            |at, data| {
                reads.push((at, data.len()));
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte = (at + i as u64) as u8;
                }
                Ok(())
            },
        )
        .unwrap();
    let expected_reads = [
        (pages[0] * 4096 + 4093, 3),
        (0x777 * 4096, 4096),
        (0x777 * 4096, 4096),
        (pages[3] * 4096, 3),
    ];
    assert_eq!(reads, expected_reads);
    let expected: Vec<_> = expected_reads
        .into_iter()
        .flat_map(|(at, n)| (0..n).map(move |i| (at + i as u64) as u8))
        .collect();
    assert_eq!(actual, expected);
    table.apply(&map).unwrap();
    table.apply(&dummy).unwrap();
    assert_eq!(table.address(4096 + 17, &[]), Ok(0x777 * 4096 + 17));
    // An engine reset discards queue ownership, not this guest-RAM table.
    // Replaying the same retired map/unmap sequence is idempotent.
    table.apply(&map).unwrap();
    table.apply(&dummy).unwrap();
    assert_eq!(table.address(4096 + 17, &[]), Ok(0x777 * 4096 + 17));
}

#[test]
fn current_aperture_map_compiles_to_physical_page_lists_only() {
    let entries = entries(1);
    let table = Table::new(&entries);
    let pages: Vec<_> = (0..16).map(|i| 0x200 + i * 7).collect();
    let mut input = tables_and_map(&pages);
    instruction(
        &mut input,
        Instruction::Transfer {
            source: 0,
            destination: PAGE_BYTES,
            bytes: PAGE_BYTES,
            direction: 1,
        },
    );
    let (output, _, _) = prepare(&input, &[], table);
    let mut data = &output[..];
    let mut found = false;
    while !data.is_empty() {
        let p = Paging::decode(data, SEGMENT).unwrap();
        if p.command == PAGING_TRANSFER {
            assert_eq!(p.offset, PAGE_BYTES * 4);
            let physical: Vec<_> = data[32..160]
                .as_chunks::<8>()
                .0
                .iter()
                .map(|p| u64::from_le_bytes(*p))
                .collect();
            assert_eq!(physical, pages.iter().map(|p| p * 4096).collect::<Vec<_>>());
            found = true;
        }
        data = &data[p.packet_bytes as usize..];
    }
    assert!(found);
    assert_eq!(table.address(0, &[]), Err(Error::Invalid));
}
