//! Persistent storage for paired Bluetooth devices and link keys.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

pub const APP_ID: &str = "local.syahril.bt-audio-receiver";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDevice {
    pub bd_addr: String,
    pub link_key: String,
    pub key_type: u8,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreData {
    pub version: u32,
    pub last_connected: Option<String>,
    pub devices: Vec<StoredDevice>,
}

impl Default for StoreData {
    fn default() -> Self {
        Self {
            version: 1,
            last_connected: None,
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("HOME environment variable is not set")]
    MissingHome,
    #[error("store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt store JSON: {0}")]
    Corrupt(#[from] serde_json::Error),
}

pub fn default_store_path() -> Result<PathBuf, StoreError> {
    store_path_from_home(std::env::var_os("HOME").as_deref())
}

fn store_path_from_home(home: Option<&OsStr>) -> Result<PathBuf, StoreError> {
    let home = home
        .filter(|value| !value.is_empty())
        .ok_or(StoreError::MissingHome)?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join(APP_ID)
        .join("devices.json"))
}

#[derive(Debug, Clone)]
pub struct DeviceStore {
    path: PathBuf,
}

impl DeviceStore {
    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<StoreData, StoreError> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(StoreData::default()),
            Err(err) => Err(StoreError::Io(err)),
        }
    }

    pub fn save(&self, data: &StoreData) -> Result<(), StoreError> {
        let json = serde_json::to_vec_pretty(data)?;

        let parent = match self.path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => {
                DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
                fs::set_permissions(dir, Permissions::from_mode(0o700))?;
                dir
            }
            _ => Path::new("."),
        };

        let (tmp_path, tmp_file) = create_unique_temp_file(parent, &self.path)?;
        let write_result = (|| -> io::Result<()> {
            let mut file = tmp_file;
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(&json)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(StoreError::Io(err));
        }

        Ok(())
    }
}

fn create_unique_temp_file(parent: &Path, target_path: &Path) -> io::Result<(PathBuf, fs::File)> {
    let base_name = target_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("devices.json");
    let pid = std::process::id();

    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary store file",
    ))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn load_missing_file_returns_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::open(dir.path().join("nonexistent").join("devices.json"));

        let loaded = store.load().unwrap();
        assert_eq!(
            loaded,
            StoreData {
                version: 1,
                last_connected: None,
                devices: vec![],
            }
        );
    }

    #[test]
    fn save_and_load_round_trip_enforces_unix_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let nested_dir = dir.path().join("nested").join(APP_ID);
        let store_path = nested_dir.join("devices.json");
        let store = DeviceStore::open(store_path.clone());
        assert_eq!(store.path(), store_path.as_path());

        let data = StoreData {
            version: 1,
            last_connected: Some("AA:BB:CC:DD:EE:FF".to_string()),
            devices: vec![StoredDevice {
                bd_addr: "AA:BB:CC:DD:EE:FF".to_string(),
                link_key: "00112233445566778899aabbccddeeff".to_string(),
                key_type: 4,
                name: Some("Redmi Note 14".to_string()),
            }],
        };

        store.save(&data).unwrap();

        let dir_mode = fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let file_mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        let entries: Vec<_> = fs::read_dir(&nested_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["devices.json".to_string()]);

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded, data);
    }

    #[test]
    fn corrupt_json_returns_error_without_overwriting_file() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("devices.json");
        fs::write(&store_path, "{broken").unwrap();

        let store = DeviceStore::open(store_path.clone());
        let err = store.load().unwrap_err();
        assert!(matches!(err, StoreError::Corrupt(_)));

        let contents = fs::read_to_string(&store_path).unwrap();
        assert_eq!(contents, "{broken");
    }

    #[test]
    fn save_tightens_existing_parent_permissions_and_overwrites_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("existing");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, Permissions::from_mode(0o755)).unwrap();

        let store_path = parent.join("devices.json");
        let store = DeviceStore::open(store_path.clone());

        let first = StoreData::default();
        store.save(&first).unwrap();

        let updated = StoreData {
            version: 1,
            last_connected: Some("11:22:33:44:55:66".to_string()),
            devices: vec![StoredDevice {
                bd_addr: "11:22:33:44:55:66".to_string(),
                link_key: "ffeeddccbbaa99887766554433221100".to_string(),
                key_type: 5,
                name: None,
            }],
        };
        store.save(&updated).unwrap();

        let dir_mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let file_mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        let entries: Vec<_> = fs::read_dir(&parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["devices.json".to_string()]);
        assert_eq!(store.load().unwrap(), updated);
    }

    #[test]
    fn save_error_cleans_up_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target_is_dir = dir.path().join("devices.json");
        fs::create_dir(&target_is_dir).unwrap();

        let store = DeviceStore::open(target_is_dir);
        let err = store.save(&StoreData::default()).unwrap_err();
        assert!(matches!(err, StoreError::Io(_)));

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["devices.json".to_string()]);
    }

    #[test]
    fn store_path_from_home_validates_and_formats() {
        assert!(matches!(
            store_path_from_home(None),
            Err(StoreError::MissingHome)
        ));
        assert!(matches!(
            store_path_from_home(Some(OsStr::new(""))),
            Err(StoreError::MissingHome)
        ));

        let path = store_path_from_home(Some(OsStr::new("/Users/syahril"))).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/Users/syahril/Library/Application Support")
                .join(APP_ID)
                .join("devices.json")
        );
    }
}
