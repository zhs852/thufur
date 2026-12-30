use crate::{base::*, host::Access};
use thufur_svga::memory;

impl State {
    fn extension_io(&self, address: u64, access: Access) -> bool {
        let length = access.bytes();
        let range = [memory::Range { address, length }];
        self.ranges_io(&range, length, &mut Default::default(), 0, access, None)
    }

    pub fn extension_check(&self, address: u64, bytes: u64, write: bool) -> bool {
        self.extension_io(address, Access::Check { bytes, write })
    }

    pub fn extension_read_bytes(&self, address: u64, data: &mut [u8]) -> bool {
        self.extension_io(address, Access::Read(data))
    }

    pub fn extension_write_bytes(&self, address: u64, data: &[u8]) -> bool {
        self.extension_io(address, Access::Write(data))
    }

    pub fn extension_fence(&mut self, node: usize, serial: u64) -> bool {
        if !self.publish_fence(self.ext().nodes[node].fence_base, serial) {
            return false;
        }
        self.ext_mut().nodes[node].completed = serial;
        true
    }

    pub fn extension_segment(&mut self) -> Result<(), &'static str> {
        if !self.ext().segment.is_null() {
            return Ok(());
        }
        let bytes = self.ext().bytes;
        let (segment, cpu) = self
            .segments()
            .create(bytes)
            .ok_or("Cannot allocate the Thufur shared graphics segment")?;
        if !self.segment_attach(cpu, bytes) {
            self.segments().destroy(segment);
            return Err("Cannot map the Thufur shared graphics segment");
        }
        let e = self.ext_mut();
        (e.segment, e.cpu) = (segment, cpu);
        Ok(())
    }
}
