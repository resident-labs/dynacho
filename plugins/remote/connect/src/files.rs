use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ed25519_dalek::SigningKey;

use crate::crypto::{
    KeySet, decode_machine_key, encode_machine_key, generate_machine_key, random_b64url,
};
use crate::models::{ConnectError, JWKS_MAX_AGE_SECS};

const MACHINE_KEY_FILE: &str = "machine.key";
const TUNNEL_TOKEN_FILE: &str = "tunnel-token";
const JWKS_FILE: &str = "jwks.json";
const LOCK_FILE: &str = ".lock";

#[derive(Debug, Clone)]
pub struct ConnectFiles {
    dir: PathBuf,
}

pub struct FileLockGuard {
    file: File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl ConnectFiles {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, ConnectError> {
        let dir = data_dir.as_ref().join("connect");
        fs::create_dir_all(&dir).map_err(|err| ConnectError::Io(err.to_string()))?;
        set_dir_permissions(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn tunnel_token_path(&self) -> PathBuf {
        self.dir.join(TUNNEL_TOKEN_FILE)
    }

    pub fn has_tunnel_token(&self) -> bool {
        self.tunnel_token_path().is_file()
    }

    pub fn lock(&self) -> Result<FileLockGuard, ConnectError> {
        let path = self.dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|err| ConnectError::Io(err.to_string()))?;
        set_file_permissions(&path)?;
        file.lock()
            .map_err(|err| ConnectError::Io(err.to_string()))?;
        Ok(FileLockGuard { file })
    }

    pub fn load_existing_key(&self) -> Result<SigningKey, ConnectError> {
        let raw = fs::read_to_string(self.dir.join(MACHINE_KEY_FILE))
            .map_err(|err| ConnectError::Io(err.to_string()))?;
        decode_machine_key(&raw)
    }

    pub fn load_or_create_key(&self) -> Result<SigningKey, ConnectError> {
        let path = self.dir.join(MACHINE_KEY_FILE);
        if path.exists() {
            return self.load_existing_key();
        }
        let key = generate_machine_key()?;
        self.atomic_write(MACHINE_KEY_FILE, encode_machine_key(&key).as_bytes())?;
        Ok(key)
    }

    pub fn replace_key(&self) -> Result<SigningKey, ConnectError> {
        let key = generate_machine_key()?;
        self.atomic_write(MACHINE_KEY_FILE, encode_machine_key(&key).as_bytes())?;
        Ok(key)
    }

    pub fn save_tunnel_token(&self, token: &str) -> Result<(), ConnectError> {
        self.atomic_write(TUNNEL_TOKEN_FILE, token.as_bytes())
    }

    pub fn save_jwks(&self, keys: &KeySet) -> Result<(), ConnectError> {
        let raw = serde_json::to_vec(keys).map_err(|err| ConnectError::Io(err.to_string()))?;
        self.atomic_write(JWKS_FILE, &raw)
    }

    pub fn load_jwks(&self, now_secs: i64) -> Result<KeySet, ConnectError> {
        let path = self.dir.join(JWKS_FILE);
        let meta = fs::metadata(&path).map_err(|err| ConnectError::Io(err.to_string()))?;
        let modified = meta
            .modified()
            .map_err(|err| ConnectError::Io(err.to_string()))?;
        let mtime_secs = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        if now_secs.saturating_sub(mtime_secs) >= JWKS_MAX_AGE_SECS {
            return Err(ConnectError::InvalidState("relay keys expired".to_owned()));
        }
        let raw = fs::read(&path).map_err(|err| ConnectError::Io(err.to_string()))?;
        serde_json::from_slice(&raw).map_err(|err| ConnectError::Io(err.to_string()))
    }

    pub fn clear_all(&self) -> Result<(), ConnectError> {
        for name in [MACHINE_KEY_FILE, TUNNEL_TOKEN_FILE, JWKS_FILE] {
            let path = self.dir.join(name);
            if path.exists() {
                fs::remove_file(&path).map_err(|err| ConnectError::Io(err.to_string()))?;
            }
        }
        Ok(())
    }

    pub fn atomic_write(&self, name: &str, bytes: &[u8]) -> Result<(), ConnectError> {
        let suffix = random_b64url(12)?;
        let tmp_path = self.dir.join(format!(".connect-{suffix}.tmp"));
        let write_result = write_and_sync(&tmp_path, bytes);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, self.dir.join(name)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConnectError::Io(err.to_string()));
        }
        Ok(())
    }
}

fn write_and_sync(path: &Path, bytes: &[u8]) -> Result<(), ConnectError> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|err| ConnectError::Io(err.to_string()))?;
    set_file_permissions(path)?;
    file.write_all(bytes)
        .map_err(|err| ConnectError::Io(err.to_string()))?;
    file.sync_all()
        .map_err(|err| ConnectError::Io(err.to_string()))?;
    Ok(())
}

#[cfg(unix)]
fn set_dir_permissions(path: &Path) -> Result<(), ConnectError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|err| ConnectError::Io(err.to_string()))
}

#[cfg(not(unix))]
fn set_dir_permissions(_path: &Path) -> Result<(), ConnectError> {
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions(path: &Path) -> Result<(), ConnectError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|err| ConnectError::Io(err.to_string()))
}

#[cfg(not(unix))]
fn set_file_permissions(_path: &Path) -> Result<(), ConnectError> {
    Ok(())
}
