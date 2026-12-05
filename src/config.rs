use std::{
    env, fs,
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

#[derive(Clone, Debug)]
pub struct Home(pub PathBuf);

impl Home {
    pub fn discover() -> Result<Self> {
        if let Some(value) = env::var_os("AINOTIFY_HOME") {
            return Ok(Self(PathBuf::from(value)));
        }
        let base = if cfg!(windows) {
            env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else {
            env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    env::var_os("HOME").map(|path| PathBuf::from(path).join(".local/state"))
                })
        };
        Ok(Self(
            base.context("cannot locate the user data directory")?
                .join("AINotify"),
        ))
    }

    pub fn config_path(&self) -> PathBuf {
        self.0.join("settings.json")
    }

    pub fn status_path(&self) -> PathBuf {
        self.0.join("status.json")
    }

    pub fn queue_path(&self) -> PathBuf {
        self.0.join("queue")
    }
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub device_name: String,
    pub relay: String,
    pub include_message: bool,
    #[serde(default)]
    pub summary_only: bool,
    token: Vec<u8>,
}

impl Config {
    pub fn new(device_name: &str, relay: &str, token: &str, include_message: bool) -> Result<Self> {
        let name = device_name.trim();
        if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            bail!("enter a device name using 1–256 UTF-8 bytes");
        }
        let relay = relay_url(relay)?;
        if !(24..=512).contains(&token.len()) || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            bail!("enter a valid relay writer token");
        }
        Ok(Self {
            device_name: name.into(),
            relay,
            include_message,
            summary_only: false,
            token: protect(token.as_bytes())?,
        })
    }

    pub fn load(home: &Home) -> Result<Option<Self>> {
        read_json(&home.config_path())
    }

    pub fn save(&self, home: &Home) -> Result<()> {
        write_json(&home.config_path(), self)
    }

    pub fn token(&self) -> Result<String> {
        Ok(String::from_utf8(unprotect(&self.token)?)?)
    }
}

fn relay_url(value: &str) -> Result<String> {
    let url = Url::parse(value.trim()).context("enter an absolute relay URL")?;
    let local = is_loopback(&url);
    if url.host().is_none()
        || !(url.scheme() == "https" || (url.scheme() == "http" && local))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("use an HTTPS relay URL, or HTTP on loopback for local testing");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

pub(crate) fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::from(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::from(ip).is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    }
}

pub fn read_desktop_appearance<T: serde::de::DeserializeOwned>(home: &Home) -> Result<Option<T>> {
    read_json(&home.0.join("appearance.json"))
}

pub fn write_desktop_appearance<T: Serialize>(home: &Home, value: &T) -> Result<()> {
    write_json(&home.0.join("appearance.json"), value)
}
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => {
            Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                format!("invalid JSON in {}", path.display())
            })?))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?)
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("file has no parent directory")?;
    private_dir(dir)?;
    // tempfile persists through Win32 directly, which needs extended-length paths.
    #[cfg(windows)]
    let full_dir = fs::canonicalize(dir)?;
    #[cfg(windows)]
    let (dir, target) = (
        full_dir.as_path(),
        full_dir.join(path.file_name().context("file has no name")?),
    );
    #[cfg(not(windows))]
    let target = path;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(target)?;
    Ok(())
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

#[cfg(not(windows))]
fn protect(value: &[u8]) -> Result<Vec<u8>> {
    Ok(value.to_vec())
}

#[cfg(not(windows))]
fn unprotect(value: &[u8]) -> Result<Vec<u8>> {
    Ok(value.to_vec())
}

#[cfg(windows)]
fn protect(value: &[u8]) -> Result<Vec<u8>> {
    dpapi(value, true)
}

#[cfg(windows)]
fn unprotect(value: &[u8]) -> Result<Vec<u8>> {
    dpapi(value, false)
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // DPAPI owns the output allocation and LocalFree releases it after copying.
    unsafe {
        let status = if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if status == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_destinations_and_roundtrips_token() {
        assert!(relay_url("http://example.com").is_err());
        assert!(relay_url("https://user@example.com").is_err());
        assert!(relay_url("http://127.0.0.1:8787").is_ok());
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        let token = "sample-writer-token-for-testing-only";
        let config = Config::new("dev", "https://relay.example/", token, true).unwrap();
        config.save(&home).unwrap();
        let loaded = Config::load(&home).unwrap().unwrap();
        assert_eq!(loaded.relay, "https://relay.example");
        assert_eq!(loaded.token().unwrap(), token);
    }
}
