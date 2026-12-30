use crate::block::Block;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BLOCK: usize = 2048;
const CHUNK: u64 = 64;
const VENDOR: &str = "Thufur";
const PRODUCT: &str = "DVD-ROM";
const CD_BYTES: u64 = 700 << 20;
/// How long a swapped-in disc stays out once the guest has seen the drive
/// empty: about one media poll, so it lets go of the old disc first.
const SWAP: Duration = Duration::from_secs(1);

const NOT_READY: u8 = 0x2;
const MEDIUM_ERROR: u8 = 0x3;
const ILLEGAL_REQUEST: u8 = 0x5;
const UNIT_ATTENTION: u8 = 0x6;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Sense {
    key: u8,
    code: u8,
    qualifier: u8,
}

const INVALID_COMMAND: Sense = Sense {
    key: ILLEGAL_REQUEST,
    code: 0x20,
    qualifier: 0,
};
const INVALID_FIELD: Sense = Sense {
    key: ILLEGAL_REQUEST,
    code: 0x24,
    qualifier: 0,
};
const OUT_OF_RANGE: Sense = Sense {
    key: ILLEGAL_REQUEST,
    code: 0x21,
    qualifier: 0,
};
const MEDIUM_CHANGED: Sense = Sense {
    key: UNIT_ATTENTION,
    code: 0x28,
    qualifier: 0,
};
const NO_MEDIUM: Sense = Sense {
    key: NOT_READY,
    code: 0x3a,
    qualifier: 0,
};
const READ_ERROR: Sense = Sense {
    key: MEDIUM_ERROR,
    code: 0x11,
    qualifier: 0,
};

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    sense: Sense,
    /// The media event not yet reported through GET EVENT STATUS
    /// NOTIFICATION: 2 for a new medium, 3 for its removal.
    media_event: u8,
    /// A disc replaced another and is hidden until the guest has seen the
    /// drive empty, as a person swapping discs leaves it: a guest shown the
    /// new disc at once keeps the old one's filesystem mounted.
    swapping: bool,
    #[serde(skip)]
    emptied: Option<Instant>,
}

pub type Ejected = Arc<dyn Fn() + Send + Sync>;

pub struct Cdrom {
    image: Mutex<Option<Arc<dyn Block>>>,
    ejected: Mutex<Option<Ejected>>,
    state: Mutex<State>,
}

fn be16(bytes: &[u8]) -> usize {
    usize::from(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn be32(bytes: &[u8]) -> u64 {
    u64::from(u32::from_be_bytes(bytes[..4].try_into().unwrap()))
}

/// REQUEST SENSE: fixed-format sense data, which clears it.
fn request_sense(state: &mut Sense, cdb: &[u8]) -> Vec<u8> {
    let sense = std::mem::take(state);
    let mut data = vec![0; 18];
    (data[0], data[2], data[7]) = (0x70, sense.key, 10);
    (data[12], data[13]) = (sense.code, sense.qualifier);
    allocate(data, usize::from(cdb[4]))
}

fn allocate(mut data: Vec<u8>, length: usize) -> Vec<u8> {
    data.truncate(length);
    data
}

impl Cdrom {
    pub fn new(image: Option<Box<dyn Block>>) -> Self {
        let media_event = if image.is_some() { 2 } else { 0 };
        Self {
            image: Mutex::new(image.map(Arc::from)),
            ejected: Mutex::default(),
            state: Mutex::new(State {
                media_event,
                ..State::default()
            }),
        }
    }

    pub fn change(&self, image: Option<Box<dyn Block>>) {
        let mut state = self.state.lock().unwrap();
        let mut current = self.image.lock().unwrap();
        if image.is_some() && current.is_some() {
            if !state.swapping {
                (state.swapping, state.emptied, state.media_event) = (true, None, 3);
            }
        } else {
            state.swapping = false;
            state.media_event = if image.is_some() { 2 } else { 3 };
            if image.is_some() {
                state.sense = MEDIUM_CHANGED;
            }
        }
        *current = image.map(Arc::from);
    }

    pub fn on_eject(&self, ejected: Ejected) {
        *self.ejected.lock().unwrap() = Some(ejected);
    }

    /// Runs one CDB, handing its data for the initiator to `send` in
    /// order: whether `send` took all of it, or the sense key of a CHECK
    /// CONDITION, whose full sense REQUEST SENSE returns.
    pub fn command(&self, cdb: &[u8], send: &mut dyn FnMut(&[u8]) -> bool) -> Result<bool, u8> {
        let mut state = self.state.lock().unwrap();
        if state
            .emptied
            .is_some_and(|emptied| emptied.elapsed() >= SWAP)
        {
            (state.swapping, state.emptied, state.media_event) = (false, None, 2);
            state.sense = MEDIUM_CHANGED;
        }
        let image = if state.swapping {
            None
        } else {
            self.image.lock().unwrap().clone()
        };
        // START STOP UNIT with LoEj set and Start clear.
        if cdb[0] == 0x1b && cdb[4] & 3 == 2 && image.is_some() {
            drop(state);
            self.change(None);
            if let Some(ejected) = self.ejected.lock().unwrap().clone() {
                ejected();
            }
            return Ok(true);
        }
        let result = match cdb[0] {
            0x28 | 0xa8 => read(image.as_deref(), cdb, send),
            _ => self
                .run(&mut state, image.as_deref(), cdb)
                .map(|data| send(&data)),
        };
        // A media event poll or a missing medium tells the guest of the swap.
        let told = match &result {
            Ok(_) => cdb[0] == 0x4a,
            Err(sense) => sense.key == NOT_READY,
        };
        if state.swapping && told && state.emptied.is_none() {
            state.emptied = Some(Instant::now());
        }
        if let Err(sense) = result {
            state.sense = sense;
        }
        result.map_err(|sense| sense.key)
    }

    fn run(
        &self,
        state: &mut State,
        image: Option<&dyn Block>,
        cdb: &[u8],
    ) -> Result<Vec<u8>, Sense> {
        let medium = |data: Vec<u8>| {
            if image.is_some() {
                Ok(data)
            } else {
                Err(NO_MEDIUM)
            }
        };
        match cdb[0] {
            // TEST UNIT READY, START STOP UNIT, PREVENT ALLOW MEDIUM REMOVAL,
            // SYNCHRONIZE CACHE and SET CD SPEED.
            0x00 => medium(Vec::new()),
            0x1b | 0x1e | 0x35 | 0xbb => Ok(Vec::new()),
            0x03 => Ok(request_sense(&mut state.sense, cdb)),
            0x12 if cdb[1] & 1 != 0 => Err(INVALID_FIELD),
            0x12 => {
                let mut data = vec![0; 36];
                // CD/DVD device, removable, SPC-3, response format 2.
                (data[0], data[1], data[2], data[3], data[4]) = (0x05, 0x80, 0x05, 0x02, 31);
                text(&mut data[8..16], VENDOR);
                text(&mut data[16..32], PRODUCT);
                text(&mut data[32..36], super::FIRMWARE_REVISION);
                Ok(allocate(data, be16(&cdb[3..])))
            }
            0x1a | 0x5a => self.mode_sense(cdb),
            0x25 => {
                let last = blocks(image).saturating_sub(1) as u32;
                let mut data = last.to_be_bytes().to_vec();
                data.extend((BLOCK as u32).to_be_bytes());
                medium(data)
            }
            0x43 => read_toc(image, cdb).and_then(medium),
            0x46 => Ok(allocate(configuration(image), be16(&cdb[7..]))),
            // GET EVENT STATUS NOTIFICATION: polled media events only.
            0x4a if cdb[1] & 1 == 0 => Err(INVALID_FIELD),
            0x4a => {
                let mut data = vec![0, 6, 0x04, 0x10, 0, 0, 0, 0];
                if cdb[4] & 0x10 == 0 {
                    // No requested class is supported.
                    (data[1], data[2]) = (2, 0x80);
                    data.truncate(4);
                } else {
                    data[4] = std::mem::take(&mut state.media_event);
                    data[5] = u8::from(image.is_some()) << 1;
                }
                Ok(allocate(data, be16(&cdb[7..])))
            }
            0x51 => {
                let mut data = vec![0; 34];
                // Complete disc, last session complete, one track.
                (data[1], data[2], data[3], data[4], data[5], data[6]) = (32, 0x0e, 1, 1, 1, 1);
                medium(allocate(data, be16(&cdb[7..])))
            }
            0xbd => Ok(allocate(vec![0; 8], be16(&cdb[8..]))),
            _ => Err(INVALID_COMMAND),
        }
    }

    fn mode_sense(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        let page = cdb[2] & 0x3f;
        if page != 0x2a && page != 0x3f {
            return Err(INVALID_FIELD);
        }
        let mut capabilities = vec![0; 22];
        // Reads CD-R, CD-RW and DVD-ROM media; locking tray; eject.
        (capabilities[0], capabilities[1]) = (0x2a, 20);
        (capabilities[2], capabilities[4], capabilities[6]) = (0x3b, 0x71, 0x29);
        let ten = cdb[0] == 0x5a;
        let mut data = if ten { vec![0; 8] } else { vec![0; 4] };
        data.extend(capabilities);
        let length = data.len();
        let allocation = if ten {
            data[..2].copy_from_slice(&(length as u16 - 2).to_be_bytes());
            be16(&cdb[7..])
        } else {
            data[0] = length as u8 - 1;
            usize::from(cdb[4])
        };
        Ok(allocate(data, allocation))
    }
}

/// READ (10) and READ (12), whose blocks go out as they are read: one
/// command may ask for the whole disc.
fn read(
    image: Option<&dyn Block>,
    cdb: &[u8],
    send: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<bool, Sense> {
    let (lba, count) = read_range(cdb);
    let image = image.ok_or(NO_MEDIUM)?;
    if lba + count > blocks(Some(image)) {
        return Err(OUT_OF_RANGE);
    }
    let mut data = vec![0; count.min(CHUNK) as usize * BLOCK];
    for at in (lba..lba + count).step_by(CHUNK as usize) {
        let chunk = &mut data[..(lba + count - at).min(CHUNK) as usize * BLOCK];
        image
            .read(at * BLOCK as u64, chunk)
            .map_err(|_| READ_ERROR)?;
        if !send(chunk) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_range(cdb: &[u8]) -> (u64, u64) {
    let count = if cdb[0] == 0x28 {
        be16(&cdb[7..]) as u64
    } else {
        be32(&cdb[6..])
    };
    (be32(&cdb[2..]), count)
}

/// What a READ (10) or READ (12) `cdb` asks for past the `sent` bytes its
/// data began with: a READ (12) of the rest and the rest's length; none
/// for another command or once nothing is left.
pub fn rest_of_read(cdb: &[u8], sent: usize) -> Option<([u8; 12], usize)> {
    if !matches!(cdb[0], 0x28 | 0xa8) {
        return None;
    }
    let (lba, count) = read_range(cdb);
    let done = (sent / BLOCK) as u64;
    let left = count.checked_sub(done).filter(|&left| left > 0)?;
    let mut rest = [0; 12];
    rest[0] = 0xa8;
    rest[2..6].copy_from_slice(&((lba + done) as u32).to_be_bytes());
    rest[6..10].copy_from_slice(&(left as u32).to_be_bytes());
    Some((rest, left as usize * BLOCK))
}

fn blocks(image: Option<&dyn Block>) -> u64 {
    image.map_or(0, |image| image.size() / BLOCK as u64)
}

fn read_toc(image: Option<&dyn Block>, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
    let msf = cdb[1] & 2 != 0;
    let address = |lba: u64| -> [u8; 4] {
        if msf {
            let frames = lba + 150;
            [
                0,
                (frames / 75 / 60) as u8,
                (frames / 75 % 60) as u8,
                (frames % 75) as u8,
            ]
        } else {
            (lba as u32).to_be_bytes()
        }
    };
    let mut data = vec![0, 0, 1, 1];
    match cdb[9] >> 6 | cdb[2] & 0xf {
        0 => {
            for (track, lba) in [(1, 0), (0xaa, blocks(image))] {
                if track != 0xaa && cdb[6] > 1 {
                    continue;
                }
                data.extend([0, 0x14, track, 0]);
                data.extend(address(lba));
            }
        }
        1 => {
            data.extend([0, 0x14, 1, 0]);
            data.extend(address(0));
        }
        _ => return Err(INVALID_FIELD),
    }
    let length = data.len() as u16 - 2;
    data[..2].copy_from_slice(&length.to_be_bytes());
    Ok(allocate(data, be16(&cdb[7..])))
}

fn configuration(image: Option<&dyn Block>) -> Vec<u8> {
    let current: u16 = match image {
        None => 0,
        Some(image) if image.size() > CD_BYTES => 0x0010,
        Some(_) => 0x0008,
    };
    let mut data = vec![0; 8];
    data[6..8].copy_from_slice(&current.to_be_bytes());
    // Profile list: DVD-ROM and CD-ROM, each flagged when current.
    data.extend([0, 0, 0x03, 8]);
    for profile in [0x0010u16, 0x0008] {
        data.extend(profile.to_be_bytes());
        data.extend([u8::from(profile == current), 0]);
    }
    let length = data.len() as u32 - 4;
    data[..4].copy_from_slice(&length.to_be_bytes());
    data
}

fn text(field: &mut [u8], value: &str) {
    for (byte, value) in field
        .iter_mut()
        .zip(value.bytes().chain(std::iter::repeat(b' ')))
    {
        *byte = value;
    }
}

impl crate::snapshot::Snapshot for Cdrom {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> crate::Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::Raw;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Tests run in parallel, so each temp file gets a unique name.
    fn disc(blocks: usize) -> Box<dyn Block> {
        static DISCS: AtomicUsize = AtomicUsize::new(0);
        let file = std::env::temp_dir().join(format!(
            "thufur-disc-{}-{}",
            std::process::id(),
            DISCS.fetch_add(1, Ordering::Relaxed)
        ));
        let contents: Vec<u8> = (0..blocks).flat_map(|at| [at as u8; BLOCK]).collect();
        std::fs::write(&file, contents).unwrap();
        let image = Raw::open(&file, true).unwrap();
        std::fs::remove_file(&file).unwrap();
        Box::new(image)
    }

    fn answer(drive: &Cdrom, cdb: &[u8]) -> Result<Vec<u8>, u8> {
        let mut data = Vec::new();
        let mut send = |bytes: &[u8]| {
            data.extend_from_slice(bytes);
            true
        };
        drive.command(cdb, &mut send).map(|_| data)
    }

    #[test]
    fn a_swapped_disc_follows_an_empty_drive() {
        let drive = Cdrom::new(Some(disc(1)));
        let events = [0x4a, 1, 0, 0, 0x10, 0, 0, 0, 8, 0];
        let capacity = [0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        answer(&drive, &events).unwrap();
        drive.change(Some(disc(2)));
        assert_eq!(answer(&drive, &events).unwrap()[4..6], [3, 0]);
        assert_eq!(answer(&drive, &[0; 6]), Err(NOT_READY));
        assert_eq!(answer(&drive, &[0; 6]), Err(NOT_READY));
        let emptied = drive.state.lock().unwrap().emptied.unwrap();
        drive.state.lock().unwrap().emptied = Some(emptied - SWAP);
        assert_eq!(answer(&drive, &events).unwrap()[4..6], [2, 2]);
        assert_eq!(answer(&drive, &capacity).unwrap()[..4], [0, 0, 0, 1]);
    }

    #[test]
    fn a_read_crosses_its_chunks_in_order() {
        let drive = Cdrom::new(Some(disc(100)));
        let data = answer(&drive, &[0xa8, 0, 0, 0, 0, 1, 0, 0, 0, 99, 0, 0]).unwrap();
        assert!(data.chunks(BLOCK).map(|block| block[0]).eq(1..100));
    }
}
