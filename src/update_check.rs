//! 离线更新策略。调用者提供 GitHub Release 元数据，不联网、下载或安装。
use serde::Deserialize;
use std::time::Duration;

#[derive(Default)]
pub struct Policy {
    pub enabled: bool,
    pub since_last_attempt: Option<Duration>,
}
impl Policy {
    pub fn due(&self) -> bool {
        self.enabled
            && self
                .since_last_attempt
                .is_none_or(|t| t >= Duration::from_secs(86400))
    }
}

#[derive(Deserialize)]
pub struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

pub enum Package {
    Installer,
    Portable,
}

fn version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.');
    let mut parsed = [0; 3];
    for n in &mut parsed {
        let part = parts.next()?;
        if !part.bytes().all(|c| c.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *n = part.parse().ok()?;
    }
    parts.next().is_none().then_some(parsed)
}

impl Release {
    /// 只推荐版本号更高且同时提供目标包与校验清单的正式版。
    pub fn candidate(&self, current: &str, package: Package) -> Option<String> {
        let next = self.tag_name.strip_prefix('v')?;
        if self.draft || self.prerelease || version(next)? <= version(current)? {
            return None;
        }
        let name = match package {
            Package::Installer => format!("EasiCam-Setup-{next}.exe"),
            Package::Portable => format!("EasiCam-Portable-{next}-x64.zip"),
        };
        let has = |file: &str| self.assets.iter().any(|a| a.name == file);
        (has(&name) && has("SHA256SUMS.txt")).then_some(name)
    }
}
