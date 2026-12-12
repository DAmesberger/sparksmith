//! Where a [`PriorTuningConfig`] comes from, lowest precedence first: the
//! defaults, the `routing` object of `model.json`, the folder's
//! `prior-tuning.json`, then the caller's overrides (a `--prior-config`
//! file, single flags such as `--prior-strength`, the brief). Each layer sets
//! only the keys it names.
use std::path::Path;

use sparksmith_core::layout::autoroute::PriorTuningConfig;

/// Optional tuning file next to `model.json`.
pub const TUNING_FILE: &str = "prior-tuning.json";
/// Largest tuning (or manifest) file read for tuning.
const MAX_TUNING_BYTES: u64 = 1 << 20;

fn read_json(path: &Path) -> Result<Option<serde_json::Value>, String> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(None);
    };
    if meta.len() > MAX_TUNING_BYTES {
        return Err(format!(
            "{} is larger than {MAX_TUNING_BYTES} bytes",
            path.display()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `base` with the keys of the JSON object `over` replaced (unknown keys and
/// wrong types are refused, naming them).
pub fn overlay(
    base: &PriorTuningConfig,
    over: &serde_json::Value,
) -> Result<PriorTuningConfig, String> {
    let serde_json::Value::Object(over) = over else {
        return Err("prior tuning must be a JSON object".into());
    };
    let mut v = serde_json::to_value(base).map_err(|e| e.to_string())?;
    if let serde_json::Value::Object(m) = &mut v {
        for (k, x) in over {
            m.insert(k.clone(), x.clone());
        }
    }
    serde_json::from_value(v).map_err(|e| format!("prior tuning: {e}"))
}

/// Overlay a tuning file (`--prior-config`) onto `base`.
pub fn overlay_file(base: &PriorTuningConfig, path: &Path) -> Result<PriorTuningConfig, String> {
    match read_json(path)? {
        Some(v) => overlay(base, &v),
        None => Err(format!("{}: not found", path.display())),
    }
}

/// The folder's tuning: defaults ← `model.json` `routing` ← `prior-tuning.json`.
/// A malformed layer is skipped (the model still loads; its tuning is reported
/// by [`folder_tuning_checked`]).
pub fn folder_tuning(dir: &Path) -> PriorTuningConfig {
    folder_tuning_checked(dir).unwrap_or_default()
}

/// [`folder_tuning`], failing on the first malformed layer.
pub fn folder_tuning_checked(dir: &Path) -> Result<PriorTuningConfig, String> {
    let mut t = PriorTuningConfig::default();
    if let Some(m) = read_json(&dir.join("model.json"))?
        && let Some(r) = m.get("routing")
    {
        t = overlay(&t, r)?;
    }
    if let Some(f) = read_json(&dir.join(TUNING_FILE))? {
        t = overlay(&t, &f)?;
    }
    Ok(t)
}
