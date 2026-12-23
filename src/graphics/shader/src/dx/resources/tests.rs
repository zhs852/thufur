use crate::bytecode::Opcode;

#[test]
fn sample_level_offsets_preserve_signed_texels_and_ignore_unused_axes() {
    let bytes = |w: &[u32]| w.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    for dimension in [2, 3, 5, 7, 8] {
        let mut words = vec![
            0x40,
            0,
            0x04000058 | dimension << 11,
            0x00107000,
            0,
            0x5555,
            0x0300005a,
            0x00106000,
            0,
            0x03000065,
            0x001020f2,
            0,
            0x8f000048,
            1 | 15 << 9 | 2 << 13 | 7 << 17,
            0x001020f2,
            0,
            0x00004002,
            0x3f000000,
            0x3f000000,
            0,
            0,
            0x00107e46,
            0,
            0x00106000,
            0,
            0x00004001,
            0x3f000000,
            0x0100003e,
        ];
        words[1] = words.len() as u32;
        let p = crate::dx::parse(&bytes(&words), 1).unwrap();
        let sample = p.code.iter().find(|i| i.op == Opcode::TexLdl).unwrap();
        assert_eq!(
            sample.texel_offset,
            [
                -1,
                if matches!(dimension, 2 | 7) { 0 } else { 2 },
                if dimension == 5 { 7 } else { 0 }
            ]
        );
        let (source, _) = crate::metal::translate(&bytes(&words), 1).unwrap();
        assert!(source.contains("thufur_sample_level_offset<-1,"));
        let mut empty = words.clone();
        empty[12] = 0x8d000045;
        empty[13] = 1;
        empty.truncate(empty.len() - 3);
        empty.push(0x0100003e);
        empty[1] = empty.len() as u32;
        // The dimension names the function called, so its definition is easy
        // to take for unused.
        let mut level = words.clone();
        level[13] = 1;
        for words in [&level, &empty] {
            let (source, _) = crate::metal::translate(&bytes(words), 1).unwrap();
            let (_, call) = source.rsplit_once("thufur_reconstruct_normal(").unwrap();
            let name = call.split('(').next().unwrap();
            assert!(source.contains(&format!("float4 {name}(")), "{name}");
        }
        // With an offset, the implicit gradients pick the level.
        empty[13] |= 1 << 9;
        let (offset, _) = crate::metal::translate(&bytes(&empty), 1).unwrap();
        assert!(offset.contains("thufur_sample_level_offset<1,"), "{offset}");
        assert!(offset.contains("thufur_texture_lod("), "{offset}");
        words[2] = 0x04000058 | 6 << 11;
        assert!(crate::dx::parse(&bytes(&words), 1).is_err());
    }
}

#[test]
fn fxc_sample_positions_admit_only_one_zero_padding_word() {
    let mut words = vec![
        0x41u32, 18, 0x04002058, 0x00107000, 0, 0x5555, 0x03000065, 0x001020f2, 0, 0x0800006e,
        0x001020f2, 0, 0x00107046, 0, 0x00004001, 0, 0, 0x0100003e,
    ];
    let parse = |words: &[u32]| {
        let bytes: Vec<_> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        crate::dx::parse(&bytes, 1)
    };
    assert!(
        parse(&words)
            .unwrap()
            .code
            .iter()
            .any(|i| i.op == Opcode::SamplePos)
    );
    words[16] = 1;
    assert!(parse(&words).is_err());
    words[16] = 0;
    words.insert(17, 0);
    words[1] = words.len() as u32;
    words[9] += 1 << 24;
    assert!(parse(&words).is_err());
}
