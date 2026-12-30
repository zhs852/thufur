#[cfg(target_os = "macos")]
use std::ffi::{CStr, c_char, c_int};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    Device,
    Backend,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Severity {
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub origin: Origin,
    pub severity: Severity,
    pub message: String,
    pub detail: Option<String>,
}

pub type Reporter = fn(Report);

static REPORTER: OnceLock<Reporter> = OnceLock::new();

/// The first reporter set stays.
pub fn set_reporter(reporter: Reporter) {
    let _ = REPORTER.set(reporter);
}

pub(crate) fn report(severity: Severity, message: impl Into<String>, detail: Option<String>) {
    send(Report {
        origin: Origin::Device,
        severity,
        message: message.into(),
        detail,
    });
}

pub(crate) fn error(message: impl Into<String>, detail: Option<String>) {
    report(Severity::Error, message, detail);
}

fn send(report: Report) {
    match REPORTER.get() {
        Some(reporter) => reporter(report),
        None => {
            let origin = match report.origin {
                Origin::Device => "graphics",
                Origin::Backend => "backend",
            };
            let severity = match report.severity {
                Severity::Warning => "warning",
                Severity::Error => "error",
            };
            eprintln!("thufur: {origin} {severity}: {}", report.message);
            if let Some(detail) = &report.detail {
                eprintln!("{detail}");
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn backend(severity: Severity, message: impl Into<String>) {
    send(Report {
        origin: Origin::Backend,
        severity,
        message: message.into(),
        detail: None,
    });
}

#[cfg(target_os = "macos")]
pub(crate) type BackendReport = unsafe extern "C" fn(c_int, *const c_char, *const c_char);

#[cfg(target_os = "macos")]
/// What the backend reports through: `severity` is 0 for a warning and 1
/// for an error, and `detail` may be null.
///
/// # Safety
/// `message` and a nonnull `detail` are NUL-terminated strings.
pub(crate) unsafe extern "C" fn backend_report(
    severity: c_int,
    message: *const c_char,
    detail: *const c_char,
) {
    let text = |text: *const c_char| {
        (!text.is_null()).then(|| {
            // SAFETY: The backend passes NUL-terminated strings or a null
            // detail.
            let text = unsafe { CStr::from_ptr(text) };
            text.to_string_lossy().into_owned()
        })
    };
    send(Report {
        origin: Origin::Backend,
        severity: match severity {
            0 => Severity::Warning,
            _ => Severity::Error,
        },
        message: text(message).unwrap_or_default(),
        detail: text(detail),
    });
}
