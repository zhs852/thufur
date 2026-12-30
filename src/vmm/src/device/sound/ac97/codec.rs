use crate::host::audio;
use serde::{Deserialize, Serialize};

const RESET: usize = 0x00;
const MASTER: usize = 0x02;
const PCM: usize = 0x18;
const RECORD_GAIN: usize = 0x1c;
const POWER: usize = 0x26;
const EXTENDED_ID: usize = 0x28;
const EXTENDED_CONTROL: usize = 0x2a;
const FRONT_RATE: usize = 0x2c;
const ADC_RATE: usize = 0x32;
const VRA: u16 = 1 << 0;
/// DAC, ADC and mixer power-down requests.
const POWERED_DOWN: u16 = 0x2e00;
const ADC_DOWN: u16 = 0x0100;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Codec {
    registers: Vec<u16>,
    variable_rate: bool,
}

impl Codec {
    pub fn new(variable_rate: bool) -> Self {
        let mut codec = Self {
            registers: vec![0; 64],
            variable_rate,
        };
        codec.reset();
        codec
    }

    fn reset(&mut self) {
        self.registers.fill(0);
        // Outputs muted at 0 dB, inputs muted at their unity gain, every
        // section ready, 48 kHz, and the stereo codec's vendor ID.
        for (register, value) in [
            (MASTER, 0x8000),
            (0x06, 0x8000),
            (0x0c, 0x8008),
            (0x0e, 0x8008),
            (0x10, 0x8808),
            (0x12, 0x8808),
            (0x14, 0x8808),
            (0x16, 0x8808),
            (PCM, 0x8808),
            (0x1c, 0x8000),
            (POWER, 0x000f),
            (EXTENDED_ID, if self.variable_rate { VRA } else { 0 }),
            (FRONT_RATE, 48_000),
            (ADC_RATE, 48_000),
            (0x7c, 0x5145),
            (0x7e, 0x4d55),
        ] {
            self.registers[register / 2] = value;
        }
    }

    pub fn read(&self, register: usize) -> u16 {
        self.registers.get(register / 2).copied().unwrap_or(0)
    }

    pub fn write(&mut self, register: usize, value: u16) {
        let mask = match register {
            RESET => return self.reset(),
            0x02 | 0x10..=0x18 => 0x9f1f,
            0x06 | 0x0c => 0x801f,
            0x0a => 0x801e,
            0x0e => 0x805f,
            0x1a => 0x0707,
            0x1c => 0x8f0f,
            0x20 => 0xb380,
            // Power-down requests clear the matching ready bits.
            POWER => {
                self.registers[POWER / 2] = value & 0xff00 | !(value >> 8) & 0xf;
                return;
            }
            EXTENDED_CONTROL if self.variable_rate => VRA,
            FRONT_RATE | ADC_RATE if self.variable_rate => {
                // Without VRA enabled, the rates stay at 48 kHz.
                if self.read(EXTENDED_CONTROL) & VRA != 0 {
                    self.registers[register / 2] = value.clamp(8000, 48_000);
                }
                return;
            }
            // Optional features are absent and read as zero.
            _ => return,
        };
        if let Some(slot) = self.registers.get_mut(register / 2) {
            *slot = value & mask;
        }
        if register == EXTENDED_CONTROL && value & VRA == 0 {
            self.registers[FRONT_RATE / 2] = 48_000;
            self.registers[ADC_RATE / 2] = 48_000;
        }
    }

    pub fn rate(&self) -> u32 {
        self.read(FRONT_RATE).into()
    }

    pub fn gain(&self) -> [f32; 2] {
        if self.read(POWER) & POWERED_DOWN != 0 {
            return [0.0; 2];
        }
        audio::ac97_gain(&[self.read(MASTER), self.read(PCM)], 8)
    }

    pub fn input_rate(&self) -> u32 {
        self.read(ADC_RATE).into()
    }

    pub fn record_gain(&self) -> [f32; 2] {
        if self.read(POWER) & ADC_DOWN != 0 {
            return [0.0; 2];
        }
        audio::ac97_record_gain(self.read(RECORD_GAIN))
    }

    pub fn valid(&self) -> bool {
        self.registers.len() == 64
    }
}
