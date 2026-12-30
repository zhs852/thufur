pub const QUERY_ID: u32 = u32::from_le_bytes(*b"ThCx");
pub const QUERY_BYTES: usize = 8;
pub const UNASSIGNED: u32 = u32::MAX;

/// A render context's creation private data asking for a traditional
/// context with its ID beside its DX context, for D3D9.
pub const TRADITIONAL_ID: u32 = u32::from_le_bytes(*b"ThD9");

/// A request to show the one allocation opened on the escaping device as a
/// window head, whose picture the host shows beside the displays, or to stop.
pub const WINDOW_ID: u32 = u32::from_le_bytes(*b"ThWn");
pub const WINDOW_BYTES: usize = 12;

/// How many bytes a D3D12 texture takes in the segment: the identifier, an
/// encoded [`crate::dx12::Placement`] at 8, and the answer at 16.
pub const PLACED_ID: u32 = u32::from_le_bytes(*b"ThPl");
pub const PLACED_BYTES: usize = 24;

/// Where a page of the escaping process's VA space maps, in the same shape
/// with the VA at 8: its segment offset plus one, or zero when unmapped.
pub const MAPPED_ID: u32 = u32::from_le_bytes(*b"ThMp");

/// How many pipelines the device still builds for the scans drivers sent
/// (REG_PIPELINES_BUILDING): the identifier, then the count at 8.
pub const BUILDING_ID: u32 = u32::from_le_bytes(*b"ThBd");
pub const BUILDING_BYTES: usize = 16;

/// In REG_PLACED_QUERY: a mapping's VA and space rather than a placement.
pub const MAPPED_QUERY: u64 = 1 << 62;
pub const MAPPED_SPACE_SHIFT: u32 = 40;

pub fn placed_query(data: &[u8; PLACED_BYTES]) -> Option<u64> {
    let id = u32::from_le_bytes(data[..4].try_into().ok()?);
    (id == PLACED_ID).then(|| u64::from_le_bytes(data[8..16].try_into().unwrap()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    pub head: u32,
    pub show: bool,
}

impl Window {
    pub fn decode(data: &[u8; WINDOW_BYTES]) -> Option<Self> {
        let word =
            |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        (word(0) == WINDOW_ID && word(8) <= 1).then(|| Self {
            head: word(4),
            show: word(8) == 1,
        })
    }
}
