use super::{FILE_LIMIT, LOG, Metadata, Store, directory, storage, timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, io, path::PathBuf, sync::Arc};
use thufur_vmm_protocol::{Report, Severity};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Manager,
    Vmm,
    Graphics,
    Backend,
}

impl From<thufur_vmm_protocol::Source> for Source {
    fn from(source: thufur_vmm_protocol::Source) -> Self {
        match source {
            thufur_vmm_protocol::Source::Vmm => Self::Vmm,
            thufur_vmm_protocol::Source::Graphics => Self::Graphics,
            thufur_vmm_protocol::Source::Backend => Self::Backend,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Record {
    timestamp: u64,
    first_timestamp: u64,
    count: u64,
    severity_text: String,
    severity_number: u8,
    source: Source,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<Value>,
}

impl Record {
    /// Multi-line messages split after the first line, prepending the rest to `detail`.
    fn new(
        source: Source,
        severity: Severity,
        message: &str,
        detail: Option<String>,
        count: u64,
    ) -> Self {
        let (message, rest) = match message.split_once('\n') {
            Some((first, rest)) => (first, Some(rest.to_owned())),
            None => (message, None),
        };
        let detail = match (rest, detail) {
            (Some(rest), Some(detail)) => Some(format!("{rest}\n{detail}")),
            (rest, detail) => rest.or(detail),
        };
        let (severity_text, severity_number) = match severity {
            Severity::Warning => ("WARN", 13),
            Severity::Error => ("ERROR", 17),
        };
        let now = timestamp();
        Self {
            timestamp: now,
            first_timestamp: now,
            count,
            severity_text: severity_text.into(),
            severity_number,
            source,
            message: message.into(),
            detail,
            request: None,
            state: None,
        }
    }

    fn repeats(&self, other: &Self) -> bool {
        self.source == other.source
            && self.severity_number == other.severity_number
            && self.message == other.message
            && self.request == other.request
    }

    /// Truncates `detail`, then `message`, to fit within the log limit.
    fn line(&mut self) -> Result<String, String> {
        for _ in 0..2 {
            let line = serde_json::to_string(self).map_err(|e| e.to_string())?;
            let over = (line.len() + 1).saturating_sub(FILE_LIMIT);
            if over == 0 {
                return Ok(line);
            }
            let cut = match &mut self.detail {
                Some(detail) if detail.len() > over + 64 => detail,
                _ => &mut self.message,
            };
            let mut end = cut.len().saturating_sub(over + 64);
            while !cut.is_char_boundary(end) {
                end -= 1;
            }
            cut.truncate(end);
            cut.push_str(" [Truncated]");
        }
        Err("Log context exceeds its size limit.".into())
    }
}

#[derive(Clone)]
pub struct Archive {
    store: Store,
    id: Uuid,
    metadata: Arc<Metadata>,
}

impl Archive {
    pub(super) fn new(store: Store, metadata: Metadata) -> Self {
        Self {
            store,
            id: Uuid::new_v4(),
            metadata: Arc::new(metadata),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.store.root.join(format!("thufur-{}", self.id))
    }

    pub fn report(&self, report: Report) -> Result<(), String> {
        self.write(Record::new(
            report.source.into(),
            report.severity,
            &report.message,
            report.detail,
            report.count,
        ))
    }

    pub fn record(
        &self,
        severity: Severity,
        message: &str,
        detail: Option<String>,
    ) -> Result<(), String> {
        self.write(Record::new(Source::Manager, severity, message, detail, 1))
    }

    pub(crate) fn failure(
        &self,
        request: &Value,
        state: Option<Value>,
        error: &str,
    ) -> Result<(), String> {
        let mut record = Record::new(Source::Manager, Severity::Error, error, None, 1);
        record.request = Some(request.clone());
        record.state = state;
        self.write(record)
    }

    fn write(&self, mut record: Record) -> Result<(), String> {
        let line = record.line()?;
        let mut trimmed = self.store.trimmed.lock().unwrap();
        if trimmed.contains(&self.id) {
            return Ok(());
        }
        let path = self.path();
        if !path.exists() {
            fs::create_dir(&path).map_err(|e| e.to_string())?;
            fs::write(
                path.join("session.json"),
                serde_json::to_vec(&*self.metadata).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        directory(&path)?;
        let destination = path.join(LOG);
        let mut lines: Vec<String> = match fs::read_to_string(&destination) {
            Ok(text) => {
                storage::owned_file(&path, LOG)?;
                text.lines().map(str::to_owned).collect()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.to_string()),
        };
        let repeated = lines.iter().enumerate().find_map(|(at, line)| {
            serde_json::from_str::<Record>(line)
                .ok()
                .filter(|old| old.repeats(&record))
                .map(|old| (at, old))
        });
        match repeated {
            Some((at, mut old)) => {
                old.count = old.count.saturating_add(record.count);
                old.timestamp = record.timestamp;
                old.detail = old.detail.or(record.detail);
                lines[at] = old.line()?;
            }
            None => lines.push(line),
        }
        let mut size: usize = lines.iter().map(|line| line.len() + 1).sum();
        let mut first = 0;
        while size > FILE_LIMIT {
            size -= lines[first].len() + 1;
            first += 1;
        }
        let mut text = lines[first..].join("\n");
        text.push('\n');
        fs::write(&destination, text).map_err(|e| e.to_string())?;
        self.store.trim(&mut trimmed)
    }
}
