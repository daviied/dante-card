//! Status files under /run/dante-card, replaced atomically so readers never see half a file.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Writes `value` (with an added "updated_ms") to `path`.
pub fn write(path: &str, mut value: Value) {
    if let Some(o) = value.as_object_mut() {
        o.insert("updated_ms".into(), now_ms().into());
    }
    if let Some(dir) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, value.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Reads a status file; `None` if it is missing, broken or older than `max_age_ms`.
pub fn read(path: &str, max_age_ms: u64) -> Option<Value> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let age = now_ms().saturating_sub(v.get("updated_ms")?.as_u64()?);
    (age <= max_age_ms).then_some(v)
}
