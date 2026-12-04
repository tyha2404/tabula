//! Saved configurations of the Import and Data Transfer tools: one JSON file
//! per preset in `<config dir>/presets/<tool>/<name>.json`. Passwords are
//! never stored (connections are referenced by id, URLs without password).

use std::path::PathBuf;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const IMPORT: &str = "import";
pub const TRANSFER: &str = "transfer";

/// One mapped column of an import preset.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MappedColumn {
    pub file_column: String,
    /// Target column (empty: skipped).
    pub table_column: String,
    /// [`tabula_transfer::Conversion::key`].
    pub conversion: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportPreset {
    pub path: String,
    /// `csv`, `tsv`, `excel`, `json`.
    pub format: String,
    pub sheet: String,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub create_table: bool,
    /// `append`, `truncate`, `upsert`.
    pub mode: String,
    /// Comma separated; empty: the primary key.
    pub key_columns: String,
    /// `stop`, `skip`.
    pub on_error: String,
    pub batch_size: usize,
    pub mapping: Vec<MappedColumn>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferPreset {
    pub source_database: String,
    pub source_schema: String,
    pub tables: Vec<String>,
    /// `current`, `saved:<id>` or `url:<target without password>`.
    pub target: String,
    pub target_database: String,
    pub target_schema: String,
    pub create_missing: bool,
    pub truncate: bool,
    pub foreign_keys: bool,
    pub parallel: usize,
    pub batch_size: usize,
}

fn dir(tool: &str) -> PathBuf {
    tabula_config::config_dir().join("presets").join(tool)
}

/// A preset name as a file name (path separators and such replaced).
fn file_name(name: &str) -> String {
    let clean: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{}.json", clean.trim_start_matches('.'))
}

/// Names of the saved presets of `tool`, sorted.
pub fn list(tool: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir(tool))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".json").map(str::to_owned)
        })
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

pub fn save<T: Serialize>(tool: &str, name: &str, preset: &T) -> Result<PathBuf, String> {
    if name.trim().is_empty() {
        return Err("Enter a preset name.".into());
    }
    let dir = dir(tool);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(file_name(name));
    let text = serde_json::to_string_pretty(preset).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

pub fn load<T: DeserializeOwned>(tool: &str, name: &str) -> Result<T, String> {
    let path = dir(tool).join(file_name(name));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_file_names() {
        assert_eq!(file_name("daily load"), "daily load.json");
        assert_eq!(file_name("../x/y"), "_x_y.json");
    }

    #[test]
    fn presets_round_trip_through_json() {
        let p = ImportPreset {
            path: "/tmp/a.xlsx".into(),
            format: "excel".into(),
            sheet: "Data".into(),
            mode: "upsert".into(),
            mapping: vec![MappedColumn {
                file_column: "Id".into(),
                table_column: "id".into(),
                conversion: "integer".into(),
            }],
            ..ImportPreset::default()
        };
        let text = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<ImportPreset>(&text).unwrap(), p);
        // Missing fields take defaults (older presets keep loading).
        let t: TransferPreset = serde_json::from_str(r#"{"tables":["a"]}"#).unwrap();
        assert_eq!(t.tables, ["a"]);
        assert_eq!(t.parallel, 0);
    }
}
