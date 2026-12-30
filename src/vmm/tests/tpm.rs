use std::{fs, sync::Arc};
use thufur_vmm::{
    bus::Bus,
    device::system::tpm_tis::{self, TpmTis},
    host::tpm::Engine,
};

const BASE: u64 = 0x1000_0000;

struct Driver(Arc<Bus>);

impl Driver {
    fn write(&self, offset: u64, value: &[u8]) {
        assert!(self.0.view().write(BASE + offset, value));
    }

    fn read(&self, offset: u64, len: usize) -> u32 {
        let mut data = [0; 4];
        assert!(self.0.view().read(BASE + offset, &mut data[..len]));
        u32::from_le_bytes(data)
    }

    fn execute(&self, command: &[u8]) -> Vec<u8> {
        self.write(0x18, &[0x40]);
        assert_eq!(self.read(0x18, 4) & 0x40, 0x40);
        for (index, byte) in command.iter().enumerate() {
            // Expect stays set until the last byte.
            if index > 6 {
                assert_eq!(self.read(0x18, 1) & 0x08, 0x08);
            }
            self.write(0x24, &[*byte]);
        }
        assert_eq!(self.read(0x18, 1) & 0x88, 0x80);
        self.write(0x18, &[0x20]);
        let mut response = Vec::new();
        while self.read(0x18, 1) & 0x10 != 0 {
            response.push(self.read(0x24, 1) as u8);
        }
        response
    }
}

#[test]
fn startup_and_random_persist() {
    let state = std::env::temp_dir().join(format!("thufur-tpm-{}.state", std::process::id()));
    let _ = fs::remove_file(&state);
    let mmio = Arc::new(Bus::default());
    let device = Arc::new(TpmTis::new(Engine::start(state.clone()).unwrap()));
    mmio.insert(BASE, tpm_tis::SIZE, device.clone()).unwrap();
    let driver = Driver(Arc::clone(&mmio));

    // IBM's identity, then locality 0 granted on request.
    assert_eq!(driver.read(0xf00, 4), 0x0001_1014);
    assert_eq!(driver.read(0x00, 1) & 0xa0, 0x80);
    driver.write(0x00, &[0x02]);
    assert_eq!(driver.read(0x00, 1) & 0xa0, 0xa0);
    // Another locality waits.
    driver.write(0x1000, &[0x02]);
    assert_eq!(driver.read(0x1000, 1) & 0x24, 0x00);
    assert_eq!(driver.read(0x00, 1) & 0x04, 0x04);

    let startup = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0];
    assert_eq!(
        driver.execute(&startup),
        [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0]
    );
    let random = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7b, 0, 16];
    let response = driver.execute(&random);
    assert_eq!(response[..10], [0x80, 0x01, 0, 0, 0, 28, 0, 0, 0, 0]);
    assert_eq!(response[10..12], [0, 16]);
    // Relinquishing hands the interface to the waiting locality.
    driver.write(0x00, &[0x20]);
    assert_eq!(driver.read(0x1000, 1) & 0x20, 0x20);

    mmio.remove(BASE).unwrap();
    drop(device);
    assert!(fs::metadata(&state).unwrap().len() > 0);
    let engine = Engine::start(state.clone()).unwrap();
    let response = engine.execute(0, &startup);
    assert_eq!(response, [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0]);
    drop(engine);
    fs::remove_file(&state).unwrap();
}
