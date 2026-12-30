use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Vmm,
    Graphics,
    Backend,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Error,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Report {
    pub source: Source,
    pub severity: Severity,
    /// Single-line summary used as the deduplication key.
    pub message: String,
    pub detail: Option<String>,
    pub count: u64,
}

pub const GPU_COMMAND_FAILED: &str = "A GPU command buffer failed";
pub const COMMAND_BATCH_FAILED: &str = "Command batch failed";

impl Report {
    /// True only for failures that invalidate the guest display; other reports
    /// go to the log alone.
    pub fn breaks_display(&self) -> bool {
        self.severity == Severity::Error
            && matches!(
                (self.source, self.message.as_str()),
                (Source::Backend, GPU_COMMAND_FAILED) | (Source::Graphics, COMMAND_BATCH_FAILED)
            )
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Vmm => "vmm",
            Self::Graphics => "graphics",
            Self::Backend => "backend",
        })
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Warning => "warning",
            Self::Error => "error",
        })
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "thufur: {} {}: {}",
            self.source, self.severity, self.message
        )?;
        if self.count > 1 {
            write!(f, " ({} times)", self.count)?;
        }
        if let Some(detail) = &self.detail {
            write!(f, "\n{detail}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failed_gpu_work_breaks_the_display() {
        let report = |source, severity, message: &str| Report {
            source,
            severity,
            message: message.into(),
            detail: None,
            count: 1,
        };
        assert!(report(Source::Backend, Severity::Error, GPU_COMMAND_FAILED).breaks_display());
        assert!(report(Source::Graphics, Severity::Error, COMMAND_BATCH_FAILED).breaks_display());
        let draw = "Pipeline 70 of context 5 was not prepared";
        assert!(!report(Source::Backend, Severity::Error, draw).breaks_display());
        assert!(!report(Source::Backend, Severity::Warning, GPU_COMMAND_FAILED).breaks_display());
    }
}
