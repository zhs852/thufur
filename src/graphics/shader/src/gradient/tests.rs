use super::*;

fn fragment(body: &[u32]) -> Vec<u8> {
    [0xffff0300, 0x0200001f, 0x80000005, 0x90030000]
        .into_iter()
        .chain(body.iter().copied())
        .chain([0x02000001, 0x800f0800, 0xa0e40000, 0xffff])
        .flat_map(u32::to_le_bytes)
        .collect()
}

#[test]
fn captures_share_lanes_and_only_compute_requested_axes() {
    let bytes = fragment(&[
        0x0200005b, 0x80010000, 0x90e40000, 0x0200005b, 0x80020000, 0x90e40000,
    ]);
    let p = Program::parse(&bytes, 1).unwrap();
    assert_eq!(p.gradients.len(), 1);
    assert_eq!(p.gradients[0].lanes, 3);
    assert_eq!(cost(&p.code), 2);
    let metal = crate::metal::translate(&bytes, 1).unwrap().0;
    assert_eq!(metal.matches("= dfdx(").count(), 1);
    assert!(!metal.contains("float4 dy"));

    let bytes = fragment(&[
        0x0200005b, 0x80010000, 0x90e40000, 0x0200005c, 0x80020000, 0x90e40000, 0x0200005b,
        0x80010001, 0x90e10000,
    ]);
    let p = Program::parse(&bytes, 1).unwrap();
    assert_eq!(p.gradients.len(), 2); // Swizzles have different footprints.
    assert_eq!(cost(&p.code), 6);
    assert_eq!(p.gradients[0].lanes, 3);
    assert_eq!(p.gradients[1].lanes, 1);

    let bytes = fragment(&[
        0x0200001f, 0x90000000, 0xa00f0800, 0x0200005b, 0x80010000, 0x90e40000, 0x03000042,
        0x800f0001, 0x90e40000, 0xa0e40800,
    ]);
    let p = Program::parse(&bytes, 1).unwrap();
    assert_eq!(p.gradients.len(), 1);
    assert_eq!(cost(&p.code), 4); // Sampling still needs both axes.
}

#[test]
fn only_uniform_samples_take_implicit_derivatives() {
    for (token, coordinate, call) in [
        (0x03000042, 0x80e40000, "thufur_sample_implicit(t0,"),
        (0x03020042, 0x80e40000, "thufur_sample_gradient(t0,"), // Biased.
        (0x03000042, 0x90e40000, "thufur_sample_gradient(t0,"), // Captured.
    ] {
        let bytes = fragment(&[
            0x0200001f, 0x90000000, 0xa00f0800, 0x02000001, 0x80030000, 0x90e40000, 0x02000001,
            0x800c0000, 0xa0000000, token, 0x800f0001, coordinate, 0xa0e40800,
        ]);
        let metal = crate::metal::translate(&bytes, 1).unwrap().0;
        assert!(metal.contains(call), "{token:x} {coordinate:x}");
    }
}

#[test]
fn computed_controls_track_lanes_calls_and_loop_back_writes() {
    let setup = [
        0x02000001, 0x80030000, 0x90e40000, 0x03000002, 0x80030004, 0xa0e40000, 0xa1e40000,
        0x02000001, 0x80080004, 0x90000000,
    ];
    let branch = [
        0x02010029, 0x80000004, 0x80550004, 0x0200005b, 0x80010001, 0x80000000, 43,
    ];
    let body: Vec<_> = setup.into_iter().chain(branch).collect();
    assert!(Program::parse(&fragment(&body), 1).is_ok());
    let mut varying = body.clone();
    varying[setup.len() + 1] = 0x80ff0004;
    assert!(Program::parse(&fragment(&varying), 1).is_err());

    let loop_body: Vec<_> = setup
        .into_iter()
        .chain([0x01000026, 0xf0e40000])
        .chain(branch)
        .chain([0x02000001, 0x80010004, 0x90000000, 39])
        .collect();
    assert!(Program::parse(&fragment(&loop_body), 1).is_err());
    let mut carried = loop_body;
    let at = carried.iter().rposition(|&w| w == 0x90000000).unwrap();
    carried[at] = 0xa0000000;
    assert!(Program::parse(&fragment(&carried), 1).is_ok());

    // Taint crosses two backedges before reaching the branch condition.
    let tainted: Vec<_> = setup
        .into_iter()
        .chain([0x02000001, 0x80010005, 0xa0000000, 0x01000026, 0xf0e40000])
        .chain(branch)
        .chain([
            0x02000001, 0x80010004, 0x80000005, 0x02000001, 0x80010005, 0x90000000, 39,
        ])
        .collect();
    assert!(Program::parse(&fragment(&tainted), 1).is_err());

    let matrix: Vec<_> = setup
        .into_iter()
        .chain([
            0x02000001, 0x800f0005, 0xa0e40000, 0x02000001, 0x800f0006, 0x90000000, 0x03000018,
            0x80030007, 0xa0e40000, 0x80e40005,
        ])
        .chain([
            0x02010029, 0x80000007, 0xa0000000, 0x0200005b, 0x80010001, 0x80000000, 43,
        ])
        .collect();
    assert!(Program::parse(&fragment(&matrix), 1).is_ok());
    let mut varying_row = matrix;
    let at = varying_row.iter().position(|&w| w == 0x80000007).unwrap();
    varying_row[at] = 0x80550007;
    assert!(Program::parse(&fragment(&varying_row), 1).is_err());

    let routine: Vec<_> = setup
        .into_iter()
        .chain([0x01000019, 0xa0e41000])
        .chain([0x02000001, 0x80010004, 0x90000000])
        .chain([0x01000019, 0xa0e41000, 28, 0x0100001e, 0xa0e41000])
        .chain(branch)
        .chain([28])
        .collect();
    let bytes: Vec<_> = [0xffff0300, 0x0200001f, 0x80000005, 0x90030000]
        .into_iter()
        .chain(routine)
        .chain([0xffff])
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(Program::parse(&bytes, 1).is_err());
}
