use crate::{CursorImage, base::*};
use std::ffi::c_int;
use thufur_driver_protocol::registers as ext;

impl State {
    pub(super) fn extension_cursor_write(&mut self, address: u64, value: u64) {
        if !self.extension_display_enabled() || !self.ext().powered {
            if address == ext::REG_CURSOR_SHAPE {
                trace_vmware_cursor_shape(0, 0, 0, 0, false, false);
            }
            self.ext_mut().cursor_result = ext::RESULT_INVALID;
            return;
        }
        match address {
            ext::REG_CURSOR_SHAPE => {
                self.ext_mut().cursor_result = ext::RESULT_INVALID;
                if self.cursor_shape_define(value) {
                    self.ext_mut().cursor_result = ext::RESULT_OK;
                }
            }
            ext::REG_CURSOR_POSITION => {
                (self.cursor.x, self.cursor.y) = (value as i32, (value >> 32) as i32)
            }
            ext::REG_CURSOR_CONTROL if (value as u32) < self.display_count && value >> 33 == 0 => {
                (self.cursor.screen_id, self.cursor.on) = (value as u32, (value >> 32) as c_int);
                let (x, y) = (self.cursor.x, self.cursor.y);
                trace_vmware_cursor_control(value as u32, value >> 32 != 0, x, y);
                self.cursor_update();
            }
            _ => {}
        }
    }

    fn cursor_shape_define(&mut self, address: u64) -> bool {
        let mut header = [0; ext::CURSOR_HEADER_BYTES];
        if address == 0 || address & 3 != 0 || !self.extension_read_bytes(address, &mut header) {
            return false;
        }
        let [width, height, masked, hot] =
            [0, 4, 8, 12].map(|at| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()));
        let bytes = u64::from(width) * u64::from(height) * 4;
        let dimension = 1..=ext::CURSOR_DIMENSION;
        let header_bytes = ext::CURSOR_HEADER_BYTES as u64;
        let (hot_x, hot_y) = (hot & 0xffff, hot >> 16);
        if !dimension.contains(&width)
            || !dimension.contains(&height)
            || masked > 1
            || hot_x >= width
            || hot_y >= height
            || address > u64::MAX - header_bytes - bytes
        {
            trace_vmware_cursor_shape(width, height, hot_x, hot_y, masked != 0, false);
            return false;
        }
        let mut shape = CursorImage::new(width, height);
        (shape.xor, shape.hot_x, shape.hot_y) = (masked != 0, hot_x, hot_y);
        let valid = self.extension_read_bytes(address + header_bytes, shape.bytes_mut())
            && (masked == 0
                || shape
                    .pixels()
                    .iter()
                    .all(|pixel| matches!(pixel >> 24, 0 | 255)));
        trace_vmware_cursor_shape(width, height, hot_x, hot_y, masked != 0, valid);
        if valid {
            self.cursor_define(shape);
        }
        valid
    }
}
