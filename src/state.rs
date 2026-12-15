use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::bilibili::Credential;

/// state.bin 的自描述头：拒绝把明文 JSON 或其他文件误当凭据读取。
const MAGIC: &[u8] = b"MILKYDL-AUTH-1\n";

/// milkydl 唯一的持久状态：cookie + 风控暂停时间。
/// 存放在 state_root/state.bin，用 Windows DPAPI（CurrentUser）加密。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub credential: Credential,
    /// 风控暂停截止时间（RFC3339）；未到点前拒绝发起任何网络请求
    #[serde(default)]
    pub suspend_until: Option<String>,
}

impl State {
    pub fn path(state_root: &Path) -> PathBuf {
        state_root.join("state.bin")
    }

    pub fn load(state_root: &Path) -> Result<Self> {
        let path = Self::path(state_root);
        match std::fs::read(&path) {
            Ok(body) => {
                if !body.starts_with(MAGIC) {
                    bail!("{} 不是 milkydl 加密凭据（缺少 MAGIC 头）", path.display());
                }
                let plain = dpapi_unprotect(&body[MAGIC.len()..])
                    .with_context(|| format!("state.bin 解密失败：{}", path.display()))?;
                serde_json::from_slice(&plain)
                    .with_context(|| format!("state.bin 解析失败：{}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("state.bin 读取失败：{}", path.display())),
        }
    }

    pub fn save(&self, state_root: &Path) -> Result<()> {
        let path = Self::path(state_root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let plain = serde_json::to_vec(self)?;
        let encrypted = dpapi_protect(&plain)?;
        let mut body = Vec::with_capacity(MAGIC.len() + encrypted.len());
        body.extend_from_slice(MAGIC);
        body.extend_from_slice(&encrypted);

        let tmp = path.with_extension("bin.tmp");
        std::fs::write(&tmp, &body)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 若处于风控暂停期，返回错误（提示到点时间）
    pub fn ensure_not_suspended(&self) -> Result<()> {
        let Some(until) = &self.suspend_until else {
            return Ok(());
        };
        let until = chrono::DateTime::parse_from_rfc3339(until)
            .with_context(|| format!("suspend_until 格式非法：{until}"))?
            .with_timezone(&chrono::Local);
        let now = chrono::Local::now();
        if now < until {
            anyhow::bail!(
                "处于风控暂停期，{} 前不发起请求（请等待到点；强制解除需删除软件目录 auth/state.bin 后重新登录）",
                until.to_rfc3339()
            );
        }
        Ok(())
    }

    /// 记录风控暂停（默认 2 小时）
    pub fn suspend(&mut self, duration: std::time::Duration) {
        let until = chrono::Local::now()
            + chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::hours(2));
        self.suspend_until = Some(until.to_rfc3339());
    }

    pub fn clear_suspend(&mut self) {
        self.suspend_until = None;
    }
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    let mut input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plain.len()).context("凭据过长，无法加密")?,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptProtectData(
            &mut input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        bail!("DPAPI 加密失败：{}", std::io::Error::last_os_error());
    }
    let bytes = unsafe {
        if output.pbData.is_null() {
            Vec::new()
        } else {
            let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
            let bytes = slice.to_vec();
            LocalFree(output.pbData as HLOCAL);
            bytes
        }
    };
    Ok(bytes)
}

#[cfg(windows)]
fn dpapi_unprotect(encrypted: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let mut input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(encrypted.len()).context("凭据文件过长，无法解密")?,
        pbData: encrypted.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptUnprotectData(
            &mut input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        bail!("DPAPI 解密失败：{}", std::io::Error::last_os_error());
    }
    let bytes = unsafe {
        if output.pbData.is_null() {
            Vec::new()
        } else {
            let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
            let bytes = slice.to_vec();
            LocalFree(output.pbData as HLOCAL);
            bytes
        }
    };
    Ok(bytes)
}

#[cfg(not(windows))]
fn dpapi_protect(_plain: &[u8]) -> Result<Vec<u8>> {
    bail!("milkydl 登录态使用 Windows DPAPI 加密；非 Windows 构建拒绝回落到明文")
}

#[cfg(not(windows))]
fn dpapi_unprotect(_encrypted: &[u8]) -> Result<Vec<u8>> {
    bail!("milkydl 登录态使用 Windows DPAPI 加密；非 Windows 构建不能解密")
}
