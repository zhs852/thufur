//! The device test host: the SVGA device library on a diskless machine of RAM
//! and one PCI function, which the suites drive as a guest would, through
//! memory, port and PCI accesses.
mod dx;
mod extension;
mod guest;
mod lease;
mod machine;
pub mod sm4;
mod state;

pub use dx::{FETCHED, PASSED, Pipeline, floats, solid};
pub use extension::{Extension, Record, SEGMENT, paging};
pub use guest::{Guest, H, Rejected, W, bytes, command3d, refusal, wait, words};
pub use machine::Options;
pub use state::State;

use std::sync::Mutex;
use thufur_svga_device::{Origin, Report};

static REPORTS: Mutex<Vec<Report>> = Mutex::new(Vec::new());

/// What the devices of this process and their backend have reported.
pub fn reports() -> Vec<Report> {
    REPORTS.lock().unwrap().clone()
}

fn collect(report: Report) {
    if report.origin == Origin::Backend {
        eprintln!("{}", report.message);
    }
    REPORTS.lock().unwrap().push(report);
}
