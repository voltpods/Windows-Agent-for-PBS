//! Backup manifest (`index.json.blob`).

use serde::{Deserialize, Serialize};

pub const MANIFEST_BLOB_NAME: &str = "index.json.blob";
pub const CATALOG_NAME: &str = "catalog.pcat1.didx";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FileInfo {
    pub filename: String,
    #[serde(default = "crypt_none")]
    pub crypt_mode: String,
    pub size: u64,
    #[serde(with = "hex::serde")]
    pub csum: [u8; 32],
}

fn crypt_none() -> String {
    "none".into()
}

fn empty_object() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Manifest {
    pub backup_type: String,
    pub backup_id: String,
    pub backup_time: i64,
    pub files: Vec<FileInfo>,
    #[serde(default = "empty_object")]
    pub unprotected: serde_json::Value,
    #[serde(default)]
    pub signature: Option<String>,
}

impl Manifest {
    pub fn new(backup_type: &str, backup_id: &str, backup_time: i64) -> Self {
        Self {
            backup_type: backup_type.into(),
            backup_id: backup_id.into(),
            backup_time,
            files: Vec::new(),
            unprotected: empty_object(),
            signature: None,
        }
    }

    pub fn add_file(&mut self, filename: &str, size: u64, csum: [u8; 32]) {
        self.files.push(FileInfo { filename: filename.into(), crypt_mode: "none".into(), size, csum });
    }

    pub fn lookup(&self, filename: &str) -> Option<&FileInfo> {
        self.files.iter().find(|f| f.filename == filename)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape() {
        let mut m = Manifest::new("host", "pc1", 1_700_000_000);
        m.add_file("root.pxar.didx", 42, [0xab; 32]);
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["backup-type"], "host");
        assert_eq!(v["files"][0]["crypt-mode"], "none");
        assert_eq!(v["files"][0]["csum"], "ab".repeat(32));
        assert!(v["signature"].is_null());
        let back: Manifest = serde_json::from_value(v).unwrap();
        assert_eq!(back.files[0].size, 42);
    }
}
