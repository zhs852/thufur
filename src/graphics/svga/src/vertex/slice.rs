#![forbid(unsafe_code)]

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Input {
    pub topology: u32,
    pub count: u32,
    pub instances: u32,
    pub maximum: u32,
    pub indexed: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Slice {
    pub first: u32,
    pub count: u32,
    pub instance: u32,
    pub instances: u32,
    pub primitives: u32,
    pub vertices: u32,
}

pub fn plan(p: Input, first: u32, instance: u32) -> Slice {
    if p.indexed > 1 || instance >= p.instances || first >= p.count || p.maximum == 0 {
        return Slice::default();
    }
    let (width, step) = match p.topology {
        1 => (3, 3),
        2 => (1, 6),
        3 => (2, 3),
        7 => (4, 6),
        9 => (6, 6),
        4 | 5 | 6 | 8 | 10 => (0, if p.topology >= 7 { 6 } else { 3 }),
        11..=42 => {
            let patch = crate::geometry::tessellation::patch(p.topology);
            (patch.points, patch.step)
        }
        _ => return Slice::default(),
    };
    let maximum = p.maximum.min(crate::draw::VERTICES / step);
    if width == 0 || p.indexed != 0 && p.topology < 11 {
        // History stays on the GPU, including the delayed adjacency edge.
        let count = (p.count - first).min(if width == 0 {
            maximum.saturating_sub(1)
        } else {
            maximum * width
        });
        if count == 0 {
            return Slice::default();
        }
        let primitives = if width == 0 {
            count + 1
        } else {
            count.div_ceil(width)
        };
        let instances = if width != 0 && first == 0 && count == p.count {
            (maximum / primitives).min(p.instances - instance)
        } else {
            1
        };
        return Slice {
            first,
            count,
            instance,
            instances,
            primitives,
            vertices: primitives * step * instances,
        };
    }
    let total = p.count / width;
    let primitive = first / width;
    if primitive >= total {
        return Slice::default();
    }
    let primitives = (total - primitive).min(maximum);
    let instances = if primitive == 0 && primitives == total {
        (maximum / primitives).min(p.instances - instance)
    } else {
        1
    };
    Slice {
        first,
        count: primitives * width,
        instance,
        instances,
        primitives,
        vertices: primitives * step * instances,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indexed_lists_keep_tail_indices_after_cuts() {
        let p = Input {
            topology: 1,
            count: 10,
            instances: 1,
            maximum: 2,
            indexed: 1,
        };
        let a = plan(p, 0, 0);
        assert_eq!((a.count, a.primitives), (6, 2));
        let b = plan(p, a.count, 0);
        assert_eq!((b.first, b.count, b.primitives), (6, 4, 2));
    }
}
