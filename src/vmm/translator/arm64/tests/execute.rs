use thufur_arm64::{Arm64, HLT, HVC, State};
use thufur_translator::{Ram, Translator, Vcpu};

fn put(vm: &Translator<Arm64>, address: u64, code: &[u32]) {
    let bytes: Vec<_> = code.iter().copied().flat_map(u32::to_le_bytes).collect();
    assert!(vm.poke(address, &bytes));
}

fn guest(pc: u64, code: &[u32], run: impl FnOnce(&Translator<Arm64>, &mut Vcpu<State>)) {
    let mut ram = Ram::new(1 << 16).unwrap();
    let translator = Translator::new(Arm64::default(), 1 << 20).unwrap();
    // SAFETY: The translator and its vCPU drop before the RAM.
    unsafe { translator.map_ram(&mut ram) }.unwrap();
    put(&translator, pc, code);
    let mut cpu = translator.vcpu();
    cpu.state = State::boot(0, 0, pc, 0);
    run(&translator, &mut cpu);
}

#[test]
fn user_atomics_and_a_permission_fault_after_an_el1_read() {
    let enter = [
        0xd518_2000, // msr ttbr0_el1, x0
        0xd518_2041, // msr tcr_el1, x1
        0xd518_c002, // msr vbar_el1, x2
        0xd518_4023, // msr elr_el1, x3
        0xd518_401f, // msr spsr_el1, xzr
        0xd518_a20e, // msr mair_el1, x14
        0xd518_1006, // msr sctlr_el1, x6
        0xd503_3fdf, // isb
        0xf940_00aa, // ldr x10, [x5]
        0xd508_7804, // at s1e1r, x4
        0xd538_740f, // mrs x15, par_el1
        0xd508_7845, // at s1e0r, x5
        0xd538_7410, // mrs x16, par_el1
        0xd69f_03e0, // eret
    ];
    guest(0x4000, &enter, |vm, cpu| {
        // A 39-bit address space. Only pages 5 and 6 allow EL0.
        for (at, entry) in [
            (0x1000, 0x2003u64),
            (0x2000, 0x3003),
            (0x3020, 0x4403),
            (0x3028, 0x54c3),
            (0x3030, 0x8747), // Inner shareable, MAIR index 1
            (0x3038, 0x7403),
        ] {
            assert!(vm.poke(at, &entry.to_le_bytes()));
        }
        put(
            vm,
            0x4400,
            &[
                0xd538_520b, // mrs x11, esr_el1
                0xd538_600c, // mrs x12, far_el1
                0xd538_402d, // mrs x13, elr_el1
                0xd440_0000, // hlt #0
                0xd518_4023, // msr elr_el1, x3
                0xd69f_03e0, // eret
            ],
        );
        put(
            vm,
            0x5000,
            &[
                0x885f_fc87, // ldaxr w7, [x4]
                0x1100_04e7, // add w7, w7, #1
                0x8808_fc87, // stlxr w8, w7, [x4]
                0x8809_fc9f, // stlxr w9, wzr, [x4]
                0xb8e6_0091, // ldaddal w6, w17, [x4]
                0xb8bf_c092, // ldapr w18, [x4]
                0xf940_00aa, // ldr x10, [x5]
                0xd538_4250, // mrs x16, CurrentEL
            ],
        );
        put(vm, 0x7000, &[0x1234]);
        put(vm, 0x8000, &[41]);
        cpu.state.x[..7].copy_from_slice(&[0x1000, 25, 0x4000, 0x5000, 0x6000, 0x7000, 1]);
        cpu.state.x[14] = 0xff00;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        assert_eq!(cpu.state.pc, 0x440c);
        assert_eq!(
            &cpu.state.x[7..14],
            &[42, 0, 1, 0x1234, 0x9200_000f, 0x7000, 0x5018]
        );
        assert_eq!(&cpu.state.x[15..19], &[0xff00_0000_0000_8b80, 0x1f, 42, 43]);
        let mut data = [0; 4];
        assert!(vm.peek(0x8000, &mut data));
        assert_eq!(u32::from_le_bytes(data), 43);

        // Windows uses CurrentEL at EL0 to enter its compatibility dispatcher.
        // The exception class must be Unknown, not a trapped register access.
        cpu.state.pc += 4;
        cpu.state.x[3] = 0x501c;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        assert_eq!((cpu.state.x[11], cpu.state.x[13]), (1 << 25, 0x501c));
    });
}

#[test]
fn single_step_retries_a_watched_atomic_exactly_once() {
    let code = [
        0xd510_109f, // msr oslar_el1, xzr
        0xd518_c000, // msr vbar_el1, x0
        0xd510_0241, // msr mdscr_el1, x1
        0xd510_00c2, // msr dbgwvr0_el1, x2
        0xd510_00e3, // msr dbgwcr0_el1, x3
        0xd510_0084, // msr dbgbvr0_el1, x4
        0xd510_00a5, // msr dbgbcr0_el1, x5
        0xd503_48ff, // msr daifclr, #8
        0xd503_3fdf, // isb
        0xb8e6_0047, // ldaddal w6, w7, [x2]
        0x1100_04e7, // add w7, w7, #1
        0xd440_0000, // hlt #0
    ];
    guest(0x1000, &code, |vm, cpu| {
        put(
            vm,
            0x4200,
            &[
                0xd538_520a, // mrs x10, esr_el1
                0xd538_600b, // mrs x11, far_el1
                0xd538_402c, // mrs x12, elr_el1
                0xd538_400d, // mrs x13, spsr_el1
                0xd400_0002, // hvc #0
                0xd510_00bf, // msr dbgbcr0_el1, xzr
                0xd510_00e3, // msr dbgwcr0_el1, x3
                0xd510_0241, // msr mdscr_el1, x1
                0xd518_400d, // msr spsr_el1, x13
                0xd69f_03e0, // eret
            ],
        );
        put(vm, 0x6000, &[41]);
        // Break on the LDADD and watch its read of the first byte.
        cpu.state.x[..7].copy_from_slice(&[0x4000, 0xa000, 0x6000, 0x2b, 0x1024, 0x1e3, 1]);
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HVC);
        assert_eq!((cpu.state.x[10], cpu.state.x[12]), (0xc600_0000, 0x1024));
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HVC);
        assert_eq!(&cpu.state.x[10..13], &[0xd600_0040, 0x6000, 0x1024]);
        // Disarm the watchpoint and retry with software stepping enabled.
        cpu.state.x[3] = 0;
        cpu.state.x[1] |= 1;
        cpu.state.x[13] |= 1 << 21;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HVC);
        assert_eq!((cpu.state.x[10], cpu.state.x[12]), (0xcf00_0000, 0x1028));
        assert_eq!(cpu.state.x[7], 41);
        let mut data = [0; 4];
        assert!(vm.peek(0x6000, &mut data));
        assert_eq!(u32::from_le_bytes(data), 42);
    });
}

#[test]
fn weighted_sum_across_a_page_and_a_firmware_call() {
    // The loop crosses a page between SUBS and B.NE.
    let code = [
        0x9100_03e9, // mov x9, sp
        0x9400_0004, // bl sum
        0xd400_0842, // hvc #0x42
        0xb89f_03e8, // ldursw x8, [sp, #-16]
        0xd440_00e0, // hlt #7
        0xa9bf_7bfd, // sum: stp x29, x30, [sp, #-16]!
        0x9100_03fd, // mov x29, sp
        0xaa1f_03e3, // mov x3, xzr
        0xb880_4404, // loop: ldrsw x4, [x0], #4
        0x9b01_0c83, // madd x3, x4, x1, x3
        0xf821_7843, // str x3, [x2, x1, lsl #3]
        0x7100_0421, // subs w1, w1, #1
        0x54ff_ff81, // b.ne loop
        0xa8c1_7bfd, // ldp x29, x30, [sp], #16
        0xd65f_03c0, // ret
    ];
    let pc = 0x2000 - 12 * 4;
    guest(pc, &code, |vm, cpu| {
        let mut expected = [0u64; 257];
        let mut sum = 0u64;
        for i in 0..256u64 {
            let value = i as i32 - 125;
            assert!(vm.poke(0x3000 + i * 4, &value.to_le_bytes()));
            sum = sum.wrapping_add((value as u64).wrapping_mul(256 - i));
            expected[256 - i as usize] = sum;
        }
        cpu.state.x[..3].copy_from_slice(&[0x3000, 256, 0x4000]);
        cpu.state.x[29] = 0x8000_0001;
        cpu.state.sp = 0x8000;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HVC);
        assert_eq!((cpu.state.pc, cpu.state.immediate), (pc + 12, 0x42));
        assert_eq!(&cpu.state.x[..4], &[0x3400, 0, 0x4000, sum]);
        assert_eq!((cpu.state.x[29], cpu.state.x[30]), (0x8000_0001, pc + 8));
        assert_eq!(cpu.state.sp, 0x8000);
        assert!(cpu.lookups() < 16);
        for (index, value) in expected.into_iter().enumerate() {
            let mut data = [0; 8];
            assert!(vm.peek(0x4000 + 8 * index as u64, &mut data));
            assert_eq!(u64::from_le_bytes(data), value);
        }
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        assert_eq!((cpu.state.pc, cpu.state.immediate), (pc + 16, 7));
        assert_eq!(cpu.state.x[8], 0xffff_ffff_8000_0001);
    });
}

#[test]
fn fused_rounding_and_exception_flags_across_dispatch() {
    let code = [
        0xd518_1040, // msr cpacr_el1, x0
        0xd51b_443f, // msr fpsr, xzr
        0x1f42_0c23, // fmadd d3, d1, d2, d3
        0x1e60_1804, // fdiv d4, d0, d0
        0xd53b_4421, // mrs x1, fpsr
        0xd51b_443f, // msr fpsr, xzr
        0x9e78_00a2, // fcvtzs x2, d5
        0xd53b_4423, // mrs x3, fpsr
        0x9e78_0065, // fcvtzs x5, d3
        0xd53b_4424, // mrs x4, fpsr
        0xd51b_443f, // msr fpsr, xzr
        0x0e2a_cd28, // fmla v8.2s, v9.2s, v10.2s
        0xd53b_4428, // mrs x8, fpsr
        0xd51b_4407, // msr fpcr, x7
        0xd51b_443f, // msr fpsr, xzr
        0x2e27_dcc6, // fmul v6.2s, v6.2s, v7.2s
        0xd53b_4426, // mrs x6, fpsr
        0xd51b_443f, // msr fpsr, xzr
        0x6eb0_c96c, // fminnmv s12, v11.4s
        0xd53b_442c, // mrs x12, fpsr
        0x1e60_2080, // fcmp d4, d0
        0xd500_405f, // axflag
        0xd53b_4209, // mrs x9, nzcv
        0xd500_403f, // xaflag
        0xd53b_420a, // mrs x10, nzcv
        0x7e61_69ae, // fcvtxn s14, d13
        0x1e23_c1cf, // fcvt h15, s14
        0x1e63_c1ad, // fcvt h13, d13
        0x1e78_020d, // fcvtzs w13, d16
        0x1e7e_020e, // fjcvtzs w14, d16
        0x6ea1_bad6, // fcvtzu v22.4s, v22.4s
        0xd51b_443f, // msr fpsr, xzr
        0x5e75_dc15, // fmulx d21, d0, d21
        0x7e52_8651, // sqrdmlah h17, h18, h18
        0xd53b_442f, // mrs x15, fpsr
        0x6fb3_fa93, // sqrdmlsh v19.4s, v20.4s, v19.s[3]
        0xd440_0000, // hlt #0
    ];
    guest(0x1000, &code, |vm, cpu| {
        cpu.state.x[0] = 3 << 20;
        let bits = |n: f64| u128::from(n.to_bits());
        cpu.state.v[1] = bits(1.0 + f64::EPSILON);
        cpu.state.v[2] = bits(1.0 - f64::EPSILON);
        cpu.state.v[3] = bits(-1.0) | (u128::MAX << 64);
        cpu.state.v[5] = bits(-1.0);
        // The low product flushes to zero, the other rounds inexactly.
        cpu.state.x[7] = 1 << 24;
        cpu.state.v[6] = 0x3f80_0001_0080_0000;
        cpu.state.v[7] = 0x3f80_0001_3f00_0000;
        // Underflow is detected before rounding up to the smallest normal.
        cpu.state.v[9] = 0x0080_0000;
        cpu.state.v[10] = 0x3f7f_ffff;
        // The first pair quiets a signaling NaN. The other pair supplies -0.
        cpu.state.v[11] = 0x8000_0000_0000_0000_c000_0000_7f80_0001;
        // Just above a half-precision midpoint. Nearest f32 would lose the last bit.
        cpu.state.v[13] = bits(1.0 + 1.0 / 2048.0 + f64::EPSILON);
        cpu.state.v[16] = bits(4_294_967_332.0);
        cpu.state.v[17] = 0xffff;
        cpu.state.v[18] = 0x8000_8000;
        cpu.state.v[19] = 0x40000000_00000000_7fffffff_00000000;
        cpu.state.v[20] = 0xffffffff_00000003_80000000_00000001;
        cpu.state.v[21] = bits(f64::NEG_INFINITY);
        cpu.state.v[22] = 0x7f800000_4f000001_bf400000_7fc00000;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        // Rounding the product before adding would give zero.
        assert_eq!(cpu.state.v[3], bits(-f64::EPSILON * f64::EPSILON));
        assert_eq!(cpu.state.v[4], 0x7ff8_0000_0000_0000);
        assert_eq!(cpu.state.v[6], 0x3f80_0002_0000_0000);
        assert_eq!((cpu.state.v[8], cpu.state.x[8]), (0x0080_0000, 24));
        assert_eq!((cpu.state.v[12], cpu.state.x[12]), (0x8000_0000, 1));
        // An unordered comparison must survive conversion to external flags and back.
        assert_eq!(&cpu.state.x[9..11], &[4 << 28, 3 << 28]);
        assert_eq!((cpu.state.v[13], cpu.state.v[15]), (0x3c01, 0x3c01));
        // The same overflow saturates for FCVTZS and wraps for JavaScript.
        assert_eq!(&cpu.state.x[13..15], &[i32::MAX as u64, 36]);
        // The negative accumulator cancels the overflow of MIN times MIN.
        assert_eq!((cpu.state.v[17], cpu.state.x[15]), (0x7fff, 0));
        assert_eq!(cpu.state.v[19], 0x40000001_ffffffff_7fffffff_00000000);
        assert_eq!(cpu.state.v[21], bits(-2.0));
        assert_eq!(cpu.state.v[22], 0xffffffff_80000100_00000000_00000000);
        assert_eq!(cpu.state.fpsr, thufur_translator::SATURATED);
        assert_eq!(cpu.state.nzcv(), 0);
        assert_eq!(&cpu.state.x[1..7], &[1, u64::MAX, 0, 16, 0, 24]);
    });
}

#[test]
fn crypto_rounds_keep_key_and_message_word_order() {
    let code = [
        0xd518_1040, // msr cpacr_el1, x0
        0x4e28_4820, // aese v0.16b, v1.16b
        0x4e28_6800, // aesmc v0.16b, v0.16b
        0x4ee1_e003, // pmull2 v3.1q, v0.2d, v1.2d
        0x4e28_7802, // aesimc v2.16b, v0.16b
        0x4e28_5882, // aesd v2.16b, v4.16b
        0x6e21_1c42, // eor v2.16b, v2.16b, v1.16b
        0x5e07_40c5, // sha256h q5, q6, v7.4s
        0x5e07_5106, // sha256h2 q6, q8, v7.4s
        0xce6b_c94a, // sm4ekey v10.4s, v10.4s, v11.4s
        0xcec0_8549, // sm4e v9.4s, v10.4s
        0xd440_0000, // hlt #0
    ];
    guest(0x1000, &code, |vm, cpu| {
        cpu.state.x[0] = 3 << 20;
        let input = 0xffee_ddcc_bbaa_9988_7766_5544_3322_1100;
        cpu.state.v[0] = input;
        cpu.state.v[1] = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100;
        // Both halves take the initial state and the first four W + K words of "abc".
        cpu.state.v[5] = 0xa54ff53a_3c6ef372_bb67ae85_6a09e667;
        cpu.state.v[6] = 0x5be0cd19_1f83d9ab_9b05688c_510e527f;
        cpu.state.v[7] = 0xe9b5dba5_b5c0fbcf_71374491_a3ec9318;
        cpu.state.v[8] = cpu.state.v[5];
        // SM4 example block, whitened key and the first four round constants.
        cpu.state.v[9] = 0x76543210_fedcba98_89abcdef_01234567;
        cpu.state.v[10] = 0xc42410cc_99a12b0f_df01febf_a292ffa1;
        cpu.state.v[11] = 0x545b6269_383f464d_1c232a31_00070e15;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        // First AES-128 MixColumns output in FIPS 197, in memory order.
        assert_eq!(cpu.state.v[0], 0x1af9_b91d_293b_bef7_92bc_f557_1564_725f);
        assert_eq!(cpu.state.v[2], input);
        assert_eq!(cpu.state.v[3], 0x0093_a899_8a77_4922_7e56_2973_84c2_b8b8);
        assert_eq!(cpu.state.v[5], 0x5d6aebcd_5a6ad9ad_c8c347a7_d550f666);
        assert_eq!(cpu.state.v[6], 0xfa2a4622_78ce7989_f92939eb_24e00850);
        assert_eq!(cpu.state.v[9], 0xcc13e2ee_11c1e22a_a18b4cb2_27fad345);
    });
}

#[test]
fn interleaved_pixels_cross_pages_and_wrap_the_vector_registers() {
    let code = [
        0xd518_1040, // msr cpacr_el1, x0
        0x4cdf_403f, // ld3 {v31.16b, v0.16b, v1.16b}, [x1], #48
        0x2e22_c3e4, // umull v4.8h, v31.8b, v2.8b
        0x6e22_c3e5, // umull2 v5.8h, v31.16b, v2.16b
        0x2e23_8004, // umlal v4.8h, v0.8b, v3.8b
        0x6e23_8005, // umlal2 v5.8h, v0.16b, v3.16b
        0x7f09_9c86, // uqrshrn b6, h4, #7
        0xd53b_4424, // mrs x4, fpsr
        0x2f09_9c82, // uqrshrn v2.8b, v4.8h, #7
        0x6f09_9ca2, // uqrshrn2 v2.16b, v5.8h, #7
        0x4c9f_005f, // st4 {v31.16b, v0.16b, v1.16b, v2.16b}, [x2], #64
        0xd440_0000, // hlt #0
    ];
    guest(0x1000, &code, |vm, cpu| {
        let rgb: [u8; 48] = std::array::from_fn(|n| (n * 71) as u8);
        assert!(vm.poke(0x2ffb, &rgb));
        cpu.state.x[..3].copy_from_slice(&[3 << 20, 0x2ffb, 0x4feb]);
        cpu.state.v[2] = u128::from_le_bytes([77; 16]);
        cpu.state.v[3] = u128::from_le_bytes([179; 16]);
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        assert_eq!(&cpu.state.x[1..3], &[0x302b, 0x502b]);
        // Saturation of other pixels must not affect the scalar result or QC.
        assert_eq!((cpu.state.v[6], cpu.state.x[4]), (99, 0));
        assert_eq!(cpu.state.fpsr, thufur_translator::SATURATED);
        let mut out = [0; 64];
        assert!(vm.peek(0x4feb, &mut out));
        for (&[r, g, b], &pixel) in rgb.as_chunks::<3>().0.iter().zip(out.as_chunks::<4>().0) {
            let sum = 77 * u16::from(r) + 179 * u16::from(g);
            assert_eq!(pixel, [r, g, b, ((sum + 64) >> 7).min(255) as u8]);
        }
    });
}

#[test]
fn arithmetic_retires_up_to_a_reserved_encoding() {
    let code = [
        0xb100_0402, // adds x2, x0, #1
        0x1400_0001, // b .+4
        0x3a01_0023, // adcs w3, w1, w1
        0x9a9f_77e4, // cset x4, vs
        0xd53b_4205, // mrs x5, nzcv
        0x9ac7_0d26, // sdiv x6, x9, x7
        0x9adf_0808, // udiv x8, x0, xzr
        0xd35c_7caa, // ubfx x10, x5, #28, #4
        0x52c0_0000, // reserved: MOVZ W with a shift of 32
    ];
    guest(0x1000, &code, |vm, cpu| {
        cpu.state.x[0] = u64::MAX;
        cpu.state.x[1] = 0x7fff_ffff;
        cpu.state.x[3] = u64::MAX;
        cpu.state.x[7] = u64::MAX;
        cpu.state.x[8] = 1;
        cpu.state.x[9] = 1 << 63;
        let error = vm.run(cpu, &mut ()).unwrap_err();
        assert!(error.0.contains("0x52c00000"), "{error}");
        assert_eq!(cpu.state.pc, 0x1020);
        assert_eq!(cpu.state.x[0], u64::MAX);
        assert_eq!(
            &cpu.state.x[2..7],
            &[0, 0xffff_ffff, 1, 0x9000_0000, 1 << 63]
        );
        assert_eq!(cpu.state.x[8], 0);
        assert_eq!(cpu.state.x[10], 9);
        assert_eq!(cpu.state.nzcv(), 0x9000_0000);
    });
}

#[test]
fn stores_that_overwrite_their_base_use_its_old_value() {
    let code = [
        0xf801_0d29, // str x9, [x9, #16]!
        0xa9bf_0821, // stp x1, x2, [x1, #-16]!
        0x885f_fc87, // ldaxr w7, [x4]
        0x8804_fc82, // stlxr w4, w2, [x4]
        0xf841_0d29, // reserved: ldr x9, [x9, #16]!
    ];
    guest(0x1000, &code, |vm, cpu| {
        cpu.state.x[1] = 0x2110;
        cpu.state.x[2] = 7;
        cpu.state.x[4] = 0x2200;
        cpu.state.x[9] = 0x2000;
        let error = vm.run(cpu, &mut ()).unwrap_err();
        assert!(error.0.contains("0xf8410d29"), "{error}");
        assert_eq!(
            [1, 4, 9].map(|register| cpu.state.x[register]),
            [0x2100, 0, 0x2010]
        );
        for (address, expected) in [(0x2010, 0x2000), (0x2100, 0x2110), (0x2108, 7), (0x2200, 7)] {
            let mut data = [0; 8];
            assert!(vm.peek(address, &mut data));
            assert_eq!(u64::from_le_bytes(data), expected);
        }
    });
}

#[test]
fn an_exclusive_store_may_cover_part_of_the_reservation() {
    let code = [
        0xc87f_1881, // ldxp x1, x6, [x4]
        0x8808_7ca2, // stxr w8, w2, [x5]
        0xc85f_7c81, // ldxr x1, [x4]
        0x8809_7ca2, // stxr w9, w2, [x5]
        0xd440_0000, // hlt #0
    ];
    guest(0x1000, &code, |vm, cpu| {
        put(vm, 0x2000, &[1, 2, 3, 4]);
        cpu.state.x[2] = 7;
        cpu.state.x[4] = 0x2000;
        cpu.state.x[5] = 0x200c;
        assert_eq!(vm.run(cpu, &mut ()).unwrap(), HLT);
        assert_eq!(cpu.state.x[8..10], [0, 1]);
        let mut data = [0; 16];
        assert!(vm.peek(0x2000, &mut data));
        let expected = 1 | 2 << 32 | 3 << 64 | 7 << 96;
        assert_eq!(u128::from_le_bytes(data), expected);
    });
}
