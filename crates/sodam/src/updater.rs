//! GitHub Release updater for the user's fork (`lbg2002/sodam`), not upstream SodaM.
//! Resolves releases via HTTPS redirect first (avoiding GitHub REST API rate limits),
//! honors Linux/GNOME HTTP proxy settings, verifies SHA256SUMS & deb metadata, and
//! grants world-readable permissions on the staging `.deb` so `apt-get`'s `_apt` user
//! can install cleanly under `pkexec`.

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REPOSITORY: &str = "lbg2002/sodam";
const LATEST_WEB: &str = "https://github.com/lbg2002/sodam/releases/latest";
const LATEST_API: &str = "https://api.github.com/repos/lbg2002/sodam/releases/latest";
const MAX_INFO_SIZE: u64 = 1024 * 1024;
const MAX_PACKAGE_SIZE: u64 = 350 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct UpdateRelease {
    pub tag: String,
    pub notes: String,
    expected_hash: String,
    pub filename: String,
    package_url: String,
    checksum_url: String,
    arch: &'static str,
}

fn version_number(text: &str) -> Option<[u64; 3]> {
    let mut items = text.strip_prefix('v').unwrap_or(text).split('.');
    let version = [
        items.next()?.parse().ok()?,
        items.next()?.parse().ok()?,
        items.next()?.parse().ok()?,
    ];
    items.next().is_none().then_some(version)
}

fn deb_arch() -> Result<&'static str> {
    if !cfg!(target_os = "linux") {
        bail!("该平台暂不支持应用内安装，请手动访问 Releases");
    }
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        _ => bail!("当前 CPU 架构没有对应安装包"),
    }
}

fn normalize_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('\'').trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("socks") {
        // ureq 未启用 socks-proxy feature；仅使用 HTTP/HTTPS 代理，无代理时自动回落直连。
        return None;
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(trimmed.to_string())
    } else if trimmed.contains(':') {
        Some(format!("http://{trimmed}"))
    } else {
        None
    }
}

fn gsettings_string(schema: &str, key: &str) -> Option<String> {
    let output = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_matches('\'')
        .trim()
        .to_string();
    (!val.is_empty()).then_some(val)
}

fn detect_http_proxy() -> Option<String> {
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(val) = std::env::var(key) {
            if let Some(norm) = normalize_proxy_url(&val) {
                return Some(norm);
            }
        }
    }
    if cfg!(target_os = "linux")
        && gsettings_string("org.gnome.system.proxy", "mode").as_deref() == Some("manual")
    {
        for section in [
            "org.gnome.system.proxy.https",
            "org.gnome.system.proxy.http",
        ] {
            if let (Some(host), Some(port_raw)) = (
                gsettings_string(section, "host"),
                gsettings_string(section, "port"),
            ) {
                if let Ok(port) = port_raw.parse::<u16>() {
                    if port > 0 && !host.is_empty() {
                        return Some(format!("http://{host}:{port}"));
                    }
                }
            }
        }
    }
    None
}

fn build_agent(timeout: Duration, max_redirects: u32, proxy_url: Option<&str>) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(12))
        .timeout_read(timeout)
        .redirects(max_redirects);
    if let Some(raw) = proxy_url {
        if let Ok(proxy) = ureq::Proxy::new(raw) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build()
}

fn call_get(url: &str, timeout: Duration, max_redirects: u32) -> Result<ureq::Response> {
    if !url.starts_with("https://") {
        bail!("更新必须使用 HTTPS");
    }
    let proxy = detect_http_proxy();
    if let Some(proxy_url) = proxy.as_deref() {
        let agent = build_agent(timeout, max_redirects, Some(proxy_url));
        match agent
            .get(url)
            .set("User-Agent", "SodaM-Update-Checker")
            .call()
        {
            Ok(resp) => return Ok(resp),
            Err(ureq::Error::Status(code, _)) => {
                bail!("GitHub 返回状态 {code}");
            }
            Err(_) => {
                // 本地代理未开启时回落直连，避免代理残留阻塞更新
            }
        }
    }
    let direct = build_agent(timeout, max_redirects, None);
    match direct
        .get(url)
        .set("User-Agent", "SodaM-Update-Checker")
        .call()
    {
        Ok(resp) => Ok(resp),
        Err(ureq::Error::Status(code, _)) => bail!("GitHub 返回状态 {code}"),
        Err(err) => bail!("GitHub 连接失败：{err}"),
    }
}

fn get_bytes(url: &str, maximum: u64, timeout: Duration) -> Result<Vec<u8>> {
    let reply = call_get(url, timeout, 5)?;
    let mut bytes = Vec::new();
    reply
        .into_reader()
        .take(maximum + 1)
        .read_to_end(&mut bytes)
        .context("读取 GitHub 更新内容失败")?;
    if bytes.len() as u64 > maximum {
        bail!("更新内容超过最大限制");
    }
    Ok(bytes)
}

fn parse_redirect_tag(location: &str) -> Option<String> {
    let trimmed = location.trim();
    let idx = trimmed.find("/releases/tag/")?;
    let tail = &trimmed[idx + "/releases/tag/".len()..];
    let tag = tail.split(['?', '#', '/']).next()?.trim();
    version_number(tag).map(|_| tag.to_string())
}

fn parse_release(data: &[u8]) -> Result<(String, String)> {
    let release: serde_json::Value =
        serde_json::from_slice(data).context("Release 信息不是合法 JSON")?;
    if release["draft"] != false || release["prerelease"] != false {
        bail!("未找到正式版本");
    }
    let tag = release["tag_name"]
        .as_str()
        .filter(|tag| version_number(tag).is_some())
        .ok_or_else(|| anyhow!("不支持的 Release 版本号"))?;
    let notes = release["body"].as_str().unwrap_or_default().trim();
    Ok((tag.to_string(), notes.to_string()))
}

fn resolve_latest_release() -> Result<(String, String)> {
    // 1. Prefer GitHub web redirect (never hits GitHub REST API 60/hr IP limit)
    if let Ok(resp) = call_get(LATEST_WEB, Duration::from_secs(15), 0) {
        if let Some(location) = resp.header("location") {
            if let Some(tag) = parse_redirect_tag(location) {
                if version_number(&tag) <= version_number(env!("CARGO_PKG_VERSION")) {
                    return Ok((tag, String::new()));
                }
                // Read notes for the exact tag selected by the stable redirect.
                let url = format!("https://api.github.com/repos/{REPOSITORY}/releases/tags/{tag}");
                let data = get_bytes(&url, MAX_INFO_SIZE, Duration::from_secs(15))?;
                let (actual_tag, notes) = parse_release(&data)?;
                if actual_tag != tag {
                    bail!("发行版本已变化，请重新检查更新");
                }
                return Ok((tag, notes));
            }
        }
    }

    // 2. Fallback to GitHub JSON API
    let data = get_bytes(LATEST_API, MAX_INFO_SIZE, Duration::from_secs(15))?;
    parse_release(&data)
}

fn release_asset_url(tag: &str, name: &str) -> String {
    format!("https://github.com/{REPOSITORY}/releases/download/{tag}/{name}")
}

pub(crate) fn check_latest() -> Result<Option<UpdateRelease>> {
    let arch = deb_arch()?;
    let (tag, notes) = resolve_latest_release()?;
    let latest = version_number(&tag).ok_or_else(|| anyhow!("不支持的 Release 版本号"))?;
    let local =
        version_number(env!("CARGO_PKG_VERSION")).ok_or_else(|| anyhow!("当前软件版本号无效"))?;
    if latest <= local {
        return Ok(None);
    }

    let version = tag.strip_prefix('v').unwrap_or(&tag);
    let filename = format!("sodam_{version}_{arch}.deb");
    let checksum_url = release_asset_url(&tag, "SHA256SUMS");
    let package_url = release_asset_url(&tag, &filename);

    // Ensure the release asset & SHA256SUMS have finished uploading before offering install
    let manifest_bytes = get_bytes(&checksum_url, MAX_INFO_SIZE, Duration::from_secs(20))
        .with_context(|| format!("版本 {tag} 仍在打包或缺少 SHA256SUMS，请稍后再试"))?;
    let manifest = String::from_utf8(manifest_bytes).context("SHA256SUMS 文本无效")?;
    let expected_hash = expected_sha256(&manifest, &filename)?;

    Ok(Some(UpdateRelease {
        expected_hash,
        notes,
        package_url,
        checksum_url,
        filename,
        tag,
        arch,
    }))
}

fn expected_sha256(text: &str, filename: &str) -> Result<String> {
    let mut lines = text.lines().filter_map(|line| {
        let mut split = line.split_whitespace();
        let hash = split.next()?;
        let name = split.next()?;
        (name.trim_start_matches('*') == filename && split.next().is_none()).then_some(hash)
    });
    let sha = lines
        .next()
        .ok_or_else(|| anyhow!("SHA256SUMS 缺少安装包记录：{filename}"))?;
    if lines.next().is_some()
        || sha.len() != 64
        || !sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("SHA256SUMS 格式错误或重复");
    }
    Ok(sha.to_ascii_lowercase())
}

fn deb_field(path: &Path, field: &str) -> Result<String> {
    let output = Command::new("dpkg-deb")
        .arg("--field")
        .arg(path)
        .arg(field)
        .output()
        .context("缺少 dpkg-deb，无法安装 Debian 软件包")?;
    if !output.status.success() {
        bail!("安装包字段校验失败");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn require_deb_install() -> Result<()> {
    let output = Command::new("dpkg-query")
        .args(["-W", "-f=${Status}", "sodam"])
        .output()
        .context("无法读取已安装软件包信息")?;
    if !output.status.success()
        || String::from_utf8_lossy(&output.stdout).trim() != "install ok installed"
    {
        bail!("当前不是 deb 包安装，请到 GitHub Releases 手动更新");
    }
    Ok(())
}

fn set_progress(slot: Option<&Arc<Mutex<String>>>, text: String) {
    if let Some(slot) = slot {
        if let Ok(mut guard) = slot.lock() {
            *guard = text;
        }
    }
}

pub(crate) fn install_with_progress(
    release: &UpdateRelease,
    progress: Option<Arc<Mutex<String>>>,
) -> Result<()> {
    require_deb_install()?;
    set_progress(
        progress.as_ref(),
        "正在获取校验清单 SHA256SUMS…".to_string(),
    );
    let manifest = get_bytes(
        &release.checksum_url,
        MAX_INFO_SIZE,
        Duration::from_secs(30),
    )?;
    let manifest = String::from_utf8(manifest).context("SHA256SUMS 文本无效")?;
    let expected = expected_sha256(&manifest, &release.filename)?;

    if expected != release.expected_hash {
        bail!("安装包已变化，请重新检查更新");
    }
    let temp = tempfile::Builder::new().prefix("sodam-update-").tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755))?;
    }
    let path = temp.path().join(&release.filename);
    let mut output = File::create(&path)?;

    set_progress(progress.as_ref(), format!("正在下载 {}…", release.filename));
    let reply = call_get(&release.package_url, Duration::from_secs(300), 6)?;
    let total_len = reply
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok());
    if total_len.is_some_and(|size| size > MAX_PACKAGE_SIZE) {
        bail!("安装包超过大小限制");
    }

    let mut input = reply.into_reader();
    let mut count = 0u64;
    let mut checksum = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut last_reported_pct = 200u64;
    loop {
        let read = input.read(&mut buffer).context("下载过程中读取失败")?;
        if read == 0 {
            break;
        }
        count += read as u64;
        if count > MAX_PACKAGE_SIZE {
            bail!("安装包超过大小限制");
        }
        checksum.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;

        if let Some(total) = total_len.filter(|&t| t > 0) {
            let pct = (count * 100 / total).min(100);
            if pct != last_reported_pct && (pct.is_multiple_of(2) || pct == 100) {
                last_reported_pct = pct;
                let mb_done = count as f64 / (1024.0 * 1024.0);
                let mb_total = total as f64 / (1024.0 * 1024.0);
                set_progress(
                    progress.as_ref(),
                    format!(
                        "正在下载 {} ({pct}% · {mb_done:.1} / {mb_total:.1} MB)…",
                        release.filename
                    ),
                );
            }
        }
    }
    output.sync_all()?;
    drop(output);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // apt-get 的 `_apt` 低权限用户需要可读权限，否则 `apt-get install /tmp/...deb` 会报权限错误
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    }

    set_progress(
        progress.as_ref(),
        "正在校验 SHA-256 与包元数据…".to_string(),
    );
    if count == 0 || format!("{:x}", checksum.finalize()) != expected {
        bail!("SHA-256 校验不通过，拒绝安装");
    }
    let version = release.tag.strip_prefix('v').unwrap_or(&release.tag);
    if deb_field(&path, "Package")? != "sodam"
        || deb_field(&path, "Version")? != version
        || deb_field(&path, "Architecture")? != release.arch
    {
        bail!("安装包的包名、版本或架构不符合要求");
    }

    set_progress(
        progress.as_ref(),
        "请在系统弹窗输入密码授权安装更新…".to_string(),
    );
    // Explicit user click, then desktop polkit authorization; never run a shell.
    let result = Command::new("pkexec")
        .arg("/usr/bin/apt-get")
        .arg("install")
        .arg("-y")
        .arg("--")
        .arg(&path)
        .output()
        .context("无法启动 polkit 授权安装，请检查 pkexec")?;
    if !result.status.success() {
        let detail = String::from_utf8_lossy(&result.stderr)
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .to_string();
        if detail.is_empty() {
            bail!("更新未安装：授权取消或 apt 安装失败");
        }
        let clipped: String = detail.chars().take(120).collect();
        bail!("安装失败：{clipped}");
    }
    Ok(())
}

pub(crate) fn restart_current_app() -> Result<()> {
    let exe = std::env::current_exe().context("无法定位当前可执行文件")?;
    Command::new(exe).spawn().context("启动新版本失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_notes_require_a_stable_release() {
        let mut release = serde_json::json!({
            "tag_name": "v1.2.3", "draft": false, "prerelease": false, "body": " Fixes "
        });
        assert_eq!(
            parse_release(release.to_string().as_bytes()).unwrap(),
            ("v1.2.3".into(), "Fixes".into())
        );
        release["body"] = serde_json::Value::Null;
        assert!(parse_release(release.to_string().as_bytes())
            .unwrap()
            .1
            .is_empty());
        for flag in ["draft", "prerelease"] {
            release[flag] = true.into();
            assert!(parse_release(release.to_string().as_bytes()).is_err());
            release[flag] = false.into();
        }
    }

    #[test]
    fn semantic_version_comparison() {
        assert_eq!(version_number("v0.1.23"), Some([0, 1, 23]));
        assert!(version_number("v0.4.0") > version_number("0.1.22"));
        assert_eq!(version_number("v0.4.0-rc"), None);
    }

    #[test]
    fn checksum_validation_is_exact_and_unique() {
        let hash = "a".repeat(64);
        let filename = "sodam_0.1.23_amd64.deb";
        let manifest = format!("{hash}  {filename}\n{hash}  other.deb\n");
        assert_eq!(expected_sha256(&manifest, filename).unwrap(), hash);
        assert!(expected_sha256(&manifest, "sodam_0.1.23_arm64.deb").is_err());
        assert!(expected_sha256(&format!("{manifest}{hash}  {filename}\n"), filename).is_err());
    }

    #[test]
    fn downloads_are_scoped_to_custom_fork() {
        assert_eq!(
            release_asset_url("v0.1.23", "SHA256SUMS"),
            "https://github.com/lbg2002/sodam/releases/download/v0.1.23/SHA256SUMS"
        );
    }

    #[test]
    fn redirect_location_parses_tag() {
        assert_eq!(
            parse_redirect_tag("https://github.com/lbg2002/sodam/releases/tag/v0.1.27"),
            Some("v0.1.27".to_string())
        );
        assert_eq!(
            parse_redirect_tag("/lbg2002/sodam/releases/tag/v0.2.0?foo=1"),
            Some("v0.2.0".to_string())
        );
        assert_eq!(
            parse_redirect_tag("https://github.com/lbg2002/sodam/releases"),
            None
        );
    }

    #[test]
    fn proxy_normalization_skips_socks_and_normalizes_host_port() {
        assert_eq!(
            normalize_proxy_url("127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            normalize_proxy_url("https://127.0.0.1:8443 "),
            Some("https://127.0.0.1:8443".to_string())
        );
        assert_eq!(normalize_proxy_url("socks5://127.0.0.1:1080"), None);
        assert_eq!(normalize_proxy_url(""), None);
    }
}
