use serde::{Deserialize, Serialize};

const VENDOR: u32 = 0x1af4_0012;
const DAC: u8 = 2;
const PIN: u8 = 3;
const ADC: u8 = 4;
const MIC: u8 = 5;
/// 16-bit samples at 16 to 96 kHz.
const PCM: u32 = 1 << 17 | 0x1fc;
/// Mute and 74 steps of 1 dB, the last at 0 dB.
const STEPS: u8 = 0x4a;
const AMP: u32 = 1 << 31 | 3 << 16 | (STEPS as u32) << 8 | STEPS as u32;
const OUT_ENABLE: u8 = 1 << 6;
const IN_ENABLE: u8 = 1 << 5;
/// A green line-out jack.
const PIN_CONFIG: u32 = 4 << 12 | 0x10;
/// A pink microphone jack in an association of its own.
const MIC_CONFIG: u32 = 0xa << 20 | 9 << 12 | 0x20;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    stream: u8,
    format: u16,
    /// Left and right output amplifier: gain, and mute in bit 7.
    amp: [u8; 2],
    pin_control: u8,
    pin_config: u32,
    unsolicited: u8,
    eapd: u8,
    power: [u8; 6],
    adc_stream: u8,
    adc_format: u16,
    adc_amp: [u8; 2],
    mic_control: u8,
    mic_config: u32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            stream: 0,
            format: 0,
            amp: [STEPS; 2],
            pin_control: OUT_ENABLE,
            pin_config: PIN_CONFIG,
            unsolicited: 0,
            eapd: 0,
            power: [0; 6],
            adc_stream: 0,
            adc_format: 0,
            adc_amp: [STEPS; 2],
            mic_control: IN_ENABLE,
            mic_config: MIC_CONFIG,
        }
    }
}

impl State {
    pub fn stream(&self) -> u8 {
        self.stream >> 4
    }

    pub fn gain(&self) -> [f32; 2] {
        if self.pin_control & OUT_ENABLE == 0 {
            return [0.0; 2];
        }
        self.amp.map(amplifier)
    }

    pub fn input_stream(&self) -> u8 {
        self.adc_stream >> 4
    }

    pub fn input_gain(&self) -> [f32; 2] {
        if self.mic_control & IN_ENABLE == 0 {
            return [0.0; 2];
        }
        self.adc_amp.map(amplifier)
    }

    fn parameter(node: u8, id: u8, microphone: bool) -> u32 {
        match (node, id) {
            (1, 0x04) if microphone => 2 << 16 | 4,
            (ADC | MIC, _) if !microphone => 0,
            (ADC, 0x0a) => PCM,
            (ADC, 0x0b) => 1,
            // Input widget: stereo, an input amplifier with its own
            // parameters, format override and a connection list of one.
            (ADC, 0x09) => 1 << 20 | 1 << 8 | 1 << 4 | 1 << 3 | 1 << 1 | 1,
            (ADC, 0x0d) => AMP,
            (ADC, 0x0e) => 1,
            // Pin widget: stereo and input capable.
            (MIC, 0x09) => 4 << 20 | 1,
            (MIC, 0x0c) => 1 << 5,
            (0, 0x00) => VENDOR,
            (0 | 1, 0x01) => VENDOR,
            (0, 0x02) => 0x0010_0101,
            // Subordinate nodes: the function group, then the widgets.
            (0, 0x04) => 1 << 16 | 1,
            (1, 0x04) => 2 << 16 | 2,
            (1, 0x05) => 1,
            (1, 0x08) => 0x0808,
            (1, 0x0f) => 1,
            (1 | DAC, 0x0a) => PCM,
            (1 | DAC, 0x0b) => 1,
            // Output widget: stereo, output amplifier, amplifier and format
            // overrides.
            (DAC, 0x09) => 0x1d,
            (DAC, 0x12) => AMP,
            // Pin widget: stereo with a connection list of one.
            (PIN, 0x09) => 4 << 20 | 1 << 8 | 1,
            (PIN, 0x0c) => 1 << 4,
            (PIN, 0x0e) => 1,
            _ => 0,
        }
    }

    /// Answers `verb`, addressed to this codec; the ADC and microphone pin
    /// exist only with a `microphone`.
    pub fn verb(&mut self, verb: u32, microphone: bool) -> u32 {
        let node = (verb >> 20 & 0x7f) as u8;
        if !microphone && matches!(node, ADC | MIC) {
            return 0;
        }
        // Four-bit verbs with a 16-bit payload.
        let payload = verb as u16;
        match (node, verb >> 16 & 0xf) {
            (ADC, 0x2) => {
                self.adc_format = payload;
                return 0;
            }
            (ADC, 0xa) => return u32::from(self.adc_format),
            (ADC, 0x3) => {
                for (side, bit) in [(0, 13), (1, 12)] {
                    if payload & 1 << 14 != 0 && payload & 1 << bit != 0 {
                        self.adc_amp[side] = payload as u8;
                    }
                }
                return 0;
            }
            (ADC, 0xb) if payload & 1 << 15 == 0 => {
                return u32::from(self.adc_amp[usize::from(payload & 1 << 13 == 0)]);
            }
            (DAC, 0x2) => {
                self.format = payload;
                return 0;
            }
            (DAC, 0xa) => return u32::from(self.format),
            (DAC, 0x3) => {
                for (side, bit) in [(0, 13), (1, 12)] {
                    if payload & 1 << 15 != 0 && payload & 1 << bit != 0 {
                        self.amp[side] = payload as u8;
                    }
                }
                return 0;
            }
            (DAC, 0xb) if payload & 1 << 15 != 0 => {
                return u32::from(self.amp[usize::from(payload & 1 << 13 == 0)]);
            }
            (_, 0x2..=0x5 | 0xa..=0xd) => return 0,
            _ => {}
        }
        let payload = verb as u8;
        match (node, verb >> 8 & 0xfff) {
            (_, 0xf00) => Self::parameter(node, payload, microphone),
            (PIN, 0xf02) if payload == 0 => u32::from(DAC),
            (ADC, 0xf02) if payload == 0 => u32::from(MIC),
            (ADC, 0xf06) => self.adc_stream.into(),
            (ADC, 0x706) => {
                self.adc_stream = payload;
                0
            }
            (MIC, 0xf07) => self.mic_control.into(),
            (MIC, 0x707) => {
                self.mic_control = payload;
                0
            }
            (MIC, 0xf1c) => self.mic_config,
            (MIC, verb @ 0x71c..=0x71f) => {
                let shift = 8 * (verb - 0x71c);
                self.mic_config = self.mic_config & !(0xff << shift) | u32::from(payload) << shift;
                0
            }
            (0..=5, 0xf05) => {
                let state = self.power[usize::from(node)];
                u32::from(state << 4 | state)
            }
            (0..=5, 0x705) => {
                self.power[usize::from(node)] = payload & 0xf;
                0
            }
            (DAC, 0xf06) => self.stream.into(),
            (DAC, 0x706) => {
                self.stream = payload;
                0
            }
            (PIN, 0xf07) => self.pin_control.into(),
            (PIN, 0x707) => {
                self.pin_control = payload;
                0
            }
            (PIN, 0xf08) => self.unsolicited.into(),
            (PIN, 0x708) => {
                self.unsolicited = payload;
                0
            }
            (PIN, 0xf0c) => self.eapd.into(),
            (PIN, 0x70c) => {
                self.eapd = payload;
                0
            }
            (PIN, 0xf1c) => self.pin_config,
            (PIN, verb @ 0x71c..=0x71f) => {
                let shift = 8 * (verb - 0x71c);
                self.pin_config = self.pin_config & !(0xff << shift) | u32::from(payload) << shift;
                0
            }
            (1, 0xf20) => VENDOR,
            (1, 0x7ff) => {
                *self = Self::default();
                0
            }
            // Absent controls read as zero and ignore writes.
            _ => 0,
        }
    }
}

fn amplifier(amp: u8) -> f32 {
    if amp & 0x80 != 0 {
        0.0
    } else {
        let steps = f32::from(amp.min(STEPS)) - f32::from(STEPS);
        10f32.powf(steps / 20.0)
    }
}
