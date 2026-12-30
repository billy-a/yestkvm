//! Settings of the window itself, in `app.json`. The daemon has its own file.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The window and the update check both write.
static WRITING: Mutex<()> = Mutex::new(());

fn file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|dir| PathBuf::from(dir).join("yestkvm").join("app.json"))
}

fn read(file: &Path) -> Value {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write(file: &Path, name: &str, value: Value) -> Result<(), String> {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let mut all = read(file);
    all[name] = value;
    let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
    std::fs::write(file, text).map_err(|e| format!("write {}: {e}", file.display()))
}

pub fn get(name: &str) -> Option<Value> {
    read(&file()?).get(name).cloned()
}

pub fn set(name: &str, value: impl Into<Value>) -> Result<(), String> {
    write(&file().ok_or("no folder for settings")?, name, value.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_setting_leaves_the_others_alone() {
        let file = std::env::temp_dir().join(format!("yestkvm-prefs-{}.json", std::process::id()));
        std::fs::write(&file, "not json").unwrap();
        write(&file, "a", true.into()).unwrap();
        write(&file, "b", "1.1.0".into()).unwrap();
        write(&file, "a", false.into()).unwrap();
        assert_eq!(read(&file), json!({ "a": false, "b": "1.1.0" }));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(read(&file), json!({}));
    }
}
