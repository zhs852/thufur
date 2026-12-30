use super::{failure, instructions};
use crate::{bytecode::Error, program::Program};
use std::fmt::Write;

pub(super) fn translate(p: &Program, text: &mut String) -> Result<(), Error> {
    let group =
        p.dx.as_ref()
            .and_then(|b| b.compute.group)
            .ok_or_else(failure)?;
    let quads = p.dx.as_ref().unwrap().compute.quads;
    let mut plain = "uint3 thufur_thread, uint3 thufur_group, uint3 thufur_local, uint thufur_flat, ushort thufur_statistics_lane".to_owned();
    // Threads in 2x2 quads are numbered as the group's threads in turn.
    let mut bound = if quads {
        "uint3 thufur_group [[threadgroup_position_in_grid]], uint thufur_order [[thread_index_in_threadgroup]], ushort thufur_statistics_lane [[thread_index_in_quadgroup]]"
    } else {
        "uint3 thufur_thread [[thread_position_in_grid]], uint3 thufur_group [[threadgroup_position_in_grid]], uint3 thufur_local [[thread_position_in_threadgroup]], uint thufur_flat [[thread_index_in_threadgroup]], ushort thufur_statistics_lane [[thread_index_in_quadgroup]]"
    }
    .to_owned();
    let mut arguments =
        "thufur_thread, thufur_group, thufur_local, thufur_flat, thufur_statistics_lane".to_owned();
    super::table_arguments(p, &mut plain, &mut bound, &mut arguments);
    for key in p.dx.as_ref().unwrap().compute.shared.keys() {
        write!(plain, ", threadgroup uint *g{key}").unwrap();
        write!(arguments, ", g{key}").unwrap();
    }
    let locks = super::atomics::wide_shared(p);
    if locks {
        plain.push_str(", threadgroup atomic_uint *thufur_locks64");
        arguments.push_str(", thufur_locks64");
    }
    let calls = instructions::subroutines(p, text, &plain, &arguments)?;
    writeln!(
        text,
        "[[max_total_threads_per_threadgroup({})]] kernel void thufur_compute({bound}) {{",
        group.iter().product::<u32>()
    )
    .unwrap();
    if quads {
        let [x, y, z] = group;
        writeln!(
            text,
            "uint thufur_quad = thufur_order / 4u, thufur_corner = thufur_order % 4u;\nuint3 thufur_local = uint3(thufur_quad % {half_x}u * 2u + (thufur_corner & 1u), thufur_quad / {half_x}u % {half_y}u * 2u + thufur_corner / 2u, thufur_quad / {quads_xy}u);\nuint thufur_flat = thufur_local.x + {x}u * (thufur_local.y + {y}u * thufur_local.z);\nuint3 thufur_thread = thufur_group * uint3({x}u, {y}u, {z}u) + thufur_local;",
            half_x = x / 2,
            half_y = y / 2,
            quads_xy = x / 2 * (y / 2),
        )
        .unwrap();
    }
    for (key, shared) in &p.dx.as_ref().unwrap().compute.shared {
        writeln!(text, "threadgroup uint g{key}[{}];", shared.words).unwrap();
    }
    if locks {
        // Threadgroup memory starts undefined.
        writeln!(
            text,
            "threadgroup atomic_uint thufur_locks64[{n}];\nfor (uint l = thufur_flat; l < {n}u; l += {threads}u) atomic_store_explicit(&thufur_locks64[l], 0u, memory_order_relaxed);\nthreadgroup_barrier(mem_flags::mem_threadgroup);",
            n = super::atomics::GROUP_LOCKS,
            threads = group.iter().product::<u32>(),
        )
        .unwrap();
    }
    text.push_str(&instructions::body(
        p,
        &p.code[p.routines.main.clone()],
        true,
        &calls,
    )?);
    text.push_str("}\n");
    Ok(())
}
