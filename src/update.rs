//! GitHub Release 检查更新（方案 A：在线检查版本 + 更新说明弹窗 + 跳浏览器下载页）。
//! HTTP 请求在独立后台线程执行，不阻塞 UI 线程；外链统一通过 `opener` 打开。

use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;

use crate::config::SettingsStore;
use crate::logger;

pub const GITHUB_REPO_URL: &str = "https://github.com/NiButCrazy/ifboard-clip-sync";
pub const GITHUB_RELEASES_URL: &str = "https://github.com/NiButCrazy/ifboard-clip-sync/releases";
pub const CPUI_SITE_URL: &str = "https://cpui.io";
const GITHUB_LATEST_API: &str = "https://api.github.com/repos/NiButCrazy/ifboard-clip-sync/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub name: String,
    pub body: String,
    pub html_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking { manual: bool },
    UpToDate { latest_tag: String },
    Available { release: ReleaseInfo, manual: bool },
    Error { message: String },
}

/// 一次检查完成后的单次事件（由 `poll` 返回，只触发一次）
pub enum UpdateEvent {
    Available(ReleaseInfo, bool /* manual */),
    UpToDate(String, bool /* manual */),
    Failed(String, bool /* manual */),
}

pub struct UpdateChecker {
    state: UpdateState,
    rx: Option<mpsc::Receiver<Result<ReleaseInfo, String>>>,
    inflight_manual: bool,
    skipped_version: Option<String>,
}

impl UpdateChecker {
    pub fn new(settings: &SettingsStore) -> Self {
        Self {
            state: UpdateState::Idle,
            rx: None,
            inflight_manual: false,
            skipped_version: settings.get_string("SkippedVersion"),
        }
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    pub fn is_checking(&self) -> bool {
        matches!(self.state, UpdateState::Checking { .. })
    }

    pub fn start_check(&mut self, manual: bool) {
        if self.is_checking() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.state = UpdateState::Checking { manual };
        self.inflight_manual = manual;
        self.rx = Some(rx);

        std::thread::Builder::new()
            .name("ifboard-update-check".into())
            .spawn(move || {
                let result = fetch_latest_release();
                let _ = tx.send(result);
            })
            .ok();
    }

    /// 每帧非阻塞轮询结果；完成一次检查时返回 `Some(UpdateEvent)`
    pub fn poll(&mut self) -> Option<UpdateEvent> {
        let rx = self.rx.as_ref()?;
        let received = match rx.try_recv() {
            Ok(v) => v,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("更新检查线程意外中断".to_string())
            }
        };
        self.rx = None;
        let manual = self.inflight_manual;

        match received {
            Ok(release) => {
                let tag = release.tag_name.clone();
                if should_offer_release(
                    env!("CARGO_PKG_VERSION"),
                    &tag,
                    self.skipped_version.as_deref(),
                    manual,
                ) {
                    self.state = UpdateState::Available {
                        release: release.clone(),
                        manual,
                    };
                    Some(UpdateEvent::Available(release, manual))
                } else {
                    self.state = UpdateState::UpToDate {
                        latest_tag: tag.clone(),
                    };
                    Some(UpdateEvent::UpToDate(tag, manual))
                }
            }
            Err(e) => {
                self.state = UpdateState::Error {
                    message: e.clone(),
                };
                Some(UpdateEvent::Failed(e, manual))
            }
        }
    }

    /// 跳过当前发现的版本：持久化到 settings.json 的 `SkippedVersion`
    pub fn skip_version(&mut self, tag: &str, settings: &SettingsStore) -> Result<(), String> {
        let t = tag.to_string();
        settings.update(move |m| {
            m.insert("SkippedVersion".into(), Value::String(t));
        })?;
        self.skipped_version = Some(tag.to_string());
        self.state = UpdateState::Idle;
        Ok(())
    }
}

/// 在线查询 GitHub 最新 Release（纯后台线程函数）
pub fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent("ifboard-clip-sync-update-check")
        .build()
        .map_err(|e| format!("初始化网络客户端失败：{e}"))?;

    let resp = client
        .get(GITHUB_LATEST_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("网络连接失败：{e}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err("仓库暂无已发布的 Release".to_string());
    }
    if status == reqwest::StatusCode::FORBIDDEN || status.as_u16() == 429 {
        return Err("GitHub API 访问频率受限，请稍后再试".to_string());
    }
    if !status.is_success() {
        return Err(format!("GitHub 请求失败（HTTP {}）", status.as_u16()));
    }

    let val: Value = resp
        .json()
        .map_err(|e| format!("解析 Release 数据失败：{e}"))?;
    let tag_name = val
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if tag_name.is_empty() {
        return Err("未解析到 Release 版本号".to_string());
    }
    let html_url = val
        .get("html_url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| GITHUB_RELEASES_URL.to_string());
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let body = val
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(ReleaseInfo {
        tag_name,
        name,
        body,
        html_url,
    })
}

/// 比较语义化版本号（忽略前导 v/V，支持 x.y.z 数字段）
pub fn is_newer_version(current: &str, latest_tag: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|seg| {
                seg.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    };
    let cur = parse(current);
    let latest = parse(latest_tag);
    let n = cur.len().max(latest.len()).max(4);
    for i in 0..n {
        let a = cur.get(i).copied().unwrap_or(0);
        let b = latest.get(i).copied().unwrap_or(0);
        if b != a {
            return b > a;
        }
    }
    false
}

/// 是否应向用户提示该版本：必须比当前新；自动检查下若已被用户跳过则不打扰
pub fn should_offer_release(
    current: &str,
    latest_tag: &str,
    skipped: Option<&str>,
    manual: bool,
) -> bool {
    if !is_newer_version(current, latest_tag) {
        return false;
    }
    manual || skipped != Some(latest_tag)
}

/// 用系统默认浏览器打开 http(s) 外部链接（opener crate，禁止 file:// 或本地路径）
pub fn open_external_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if !(u.starts_with("https://") || u.starts_with("http://")) {
        return Err("仅支持 http/https 外部链接".to_string());
    }
    opener::open(u).map_err(|e| {
        logger::log(format!("open external url failed ({u}): {e}"));
        format!("打开浏览器失败：{e}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags() {
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("1.2.0", "v1.10.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
        assert!(!is_newer_version("0.1.1", "0.1.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("2.0.0", "v1.99.99"));
    }

    #[test]
    fn skipped_version_only_suppresses_auto_check() {
        assert!(!should_offer_release("0.1.0", "v0.2.0", Some("v0.2.0"), false));
        assert!(should_offer_release("0.1.0", "v0.2.0", Some("v0.2.0"), true));
        assert!(should_offer_release("0.1.0", "v0.2.0", Some("v0.1.5"), false));
        assert!(!should_offer_release("0.1.0", "v0.1.0", None, true));
    }

    #[test]
    fn external_url_guard() {
        assert!(open_external_url("file:///C:/Windows/notepad.exe").is_err());
        assert!(open_external_url("").is_err());
    }
}
