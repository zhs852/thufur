use serde_json::{Map, Value};

/// Drops non-record lines since they could contain unredacted data.
pub(super) fn redact(text: &str, home: Option<&str>) -> String {
    let mut shared = String::new();
    for line in text.lines() {
        let Ok(Value::Object(mut record)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(request) = record.get_mut("request") {
            let operation = request.get("operation").cloned();
            *request = Value::Object(Map::from_iter(
                operation.map(|operation| ("operation".to_owned(), operation)),
            ));
        }
        let mut record = Value::Object(record);
        redact_strings(&mut record, home);
        shared.push_str(&record.to_string());
        shared.push('\n');
    }
    shared
}

/// The user's home directory, which in the app's sandbox lies above its
/// container.
pub(super) fn home() -> Option<String> {
    let home = std::env::home_dir()?.into_os_string().into_string().ok()?;
    let home = match home.find("/Library/Containers/") {
        Some(container) => home[..container].to_owned(),
        None => home,
    };
    (home.len() > 1).then_some(home)
}

fn redact_strings(value: &mut Value, home: Option<&str>) {
    match value {
        Value::String(text) => *text = paths(text, home),
        Value::Array(values) => values.iter_mut().for_each(|v| redact_strings(v, home)),
        Value::Object(fields) => fields.values_mut().for_each(|v| redact_strings(v, home)),
        _ => {}
    }
}

fn paths(text: &str, home: Option<&str>) -> String {
    let mut text = text.to_owned();
    if let Some(home) = home.filter(|home| !home.is_empty()) {
        let mut redacted = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find(home) {
            let after = &rest[at + home.len()..];
            let whole = !after
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || "._-".contains(c));
            redacted.push_str(&rest[..at]);
            redacted.push_str(if whole { "~" } else { home });
            rest = after;
        }
        redacted.push_str(rest);
        text = redacted;
    }
    const VOLUMES: &str = "/Volumes/";
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find(VOLUMES) {
        let name = &rest[at + VOLUMES.len()..];
        let end = name
            .find(|c: char| "/:\n\"'”’".contains(c))
            .unwrap_or(name.len());
        redacted.push_str(&rest[..at + VOLUMES.len()]);
        if end > 0 {
            redacted.push('…');
        }
        rest = &name[end..];
    }
    redacted.push_str(rest);
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_logs_drop_request_arguments_and_private_paths() {
        let log = concat!(
            r#"{"timestamp":2,"source":"manager","message":"Cannot open /Users/kim/Disks/a.img: denied","request":{"operation":"create","config":{"name":"Secret"},"disks":["/Volumes/My Disk/b.img"]},"state":{"status":"stopped","error":"/Volumes/Backup/c.thufur is gone"}}"#,
            "\n",
            "not a record /Users/kim\n",
            r#"{"timestamp":3,"source":"vmm","message":"/Users/kimberly and /Users/kim","detail":"/Volumes/X: full"}"#,
            "\n",
        );
        let shared: Vec<Value> = redact(log, Some("/Users/kim"))
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            shared,
            [
                serde_json::json!({
                    "timestamp": 2, "source": "manager",
                    "message": "Cannot open ~/Disks/a.img: denied",
                    "request": {"operation": "create"},
                    "state": {"status": "stopped", "error": "/Volumes/…/c.thufur is gone"}
                }),
                serde_json::json!({
                    "timestamp": 3, "source": "vmm",
                    "message": "/Users/kimberly and ~", "detail": "/Volumes/…: full"
                }),
            ]
        );
    }
}
