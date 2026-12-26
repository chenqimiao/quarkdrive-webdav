use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use dashmap::DashMap;
use reqwest::header::{HeaderMap, SET_COOKIE};
use tracing::{info, warn};

/// 夸克核心鉴权 Cookie 名称。响应头 `Set-Cookie` 携带这些键时总是接受更新，
/// 即使初始 Cookie 字符串中尚未包含该键。
fn is_quark_auth_cookie(name: &str) -> bool {
    matches!(
        name,
        "__puus" | "__pus" | "__kp" | "__kps" | "__ktd" | "__uid" | "b-user-id"
    )
}

/// 解析请求头格式的 Cookie 字符串（`k1=v1; k2=v2`）。
pub fn parse_cookie_str(raw: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for part in raw.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                pairs.push((k.to_string(), v.to_string()));
            }
        }
    }
    pairs
}

/// 解析单条 HTTP `Set-Cookie` 响应头，返回 `(name, value)`。
/// 如果携带 `Max-Age=0`、值为空或为 `"deleted"`，则返回 `None`。
pub fn parse_set_cookie(header_val: &str) -> Option<(String, String)> {
    let mut segments = header_val.split(';');
    let first = segments.next()?.trim();

    for attr in segments {
        let attr = attr.trim();
        if let Some((k, v)) = attr.split_once('=') {
            if k.trim().eq_ignore_ascii_case("max-age") && v.trim() == "0" {
                return None;
            }
        }
    }

    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    let value = value.trim();
    if name.is_empty() || value.is_empty() || value.eq_ignore_ascii_case("deleted") {
        return None;
    }
    Some((name.to_string(), value.to_string()))
}

/// 将 Cookie 文本原子写入文件（Unix 下收紧权限为 `0600`）。
pub async fn save_raw_to_file(path: &Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("failed to create cookie directory: {}", parent.display()))?;
        }
    }

    let mut tmp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "cookie".into());
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    tokio::fs::write(&tmp_path, content)
        .await
        .with_context(|| format!("failed to write temp cookie file: {}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&tmp_path, perms)
            .with_context(|| format!("failed to set permissions on {}", tmp_path.display()))?;
    }

    if let Err(rename_err) = tokio::fs::rename(&tmp_path, path).await {
        // Windows 上目标文件已存在时 rename 可能失败，回退为直接覆盖并清理临时文件。
        #[cfg(windows)]
        {
            let write_res = tokio::fs::write(path, content).await;
            let _ = tokio::fs::remove_file(&tmp_path).await;
            write_res.with_context(|| {
                format!(
                    "failed to replace cookie file {} (rename err: {})",
                    path.display(),
                    rename_err
                )
            })?;
        }
        #[cfg(not(windows))]
        {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(rename_err).with_context(|| {
                format!(
                    "failed to atomically move {} to {}",
                    tmp_path.display(),
                    path.display()
                )
            });
        }
    }

    Ok(())
}

#[derive(Debug, Clone)]
pub struct CookieStore {
    inner: Arc<DashMap<String, String>>,
    file_path: Option<PathBuf>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl CookieStore {
    pub fn from_map(map: Arc<DashMap<String, String>>, file_path: Option<PathBuf>) -> Self {
        Self {
            inner: map,
            file_path,
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn from_raw(raw: &str, file_path: Option<PathBuf>) -> Self {
        let map = Arc::new(DashMap::new());
        for (k, v) in parse_cookie_str(raw) {
            map.insert(k, v);
        }
        Self::from_map(map, file_path)
    }

    /// 优先从 `cookie_file` 加载（若文件存在且非空）；否则回退至 `cli_cookie`
    /// 并在指定了 `cookie_file` 时立即落盘保存。
    pub async fn load_or_init(
        cli_cookie: Option<String>,
        cookie_file: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        if let Some(ref path) = cookie_file {
            if path.exists() {
                let content = tokio::fs::read_to_string(path)
                    .await
                    .with_context(|| format!("failed to read cookie file: {}", path.display()))?;
                if !content.trim().is_empty() {
                    info!(path = %path.display(), "loaded quark cookie from file");
                    return Ok(Self::from_raw(&content, cookie_file));
                }
            }
        }

        if let Some(raw) = cli_cookie {
            if !raw.trim().is_empty() {
                let store = Self::from_raw(&raw, cookie_file.clone());
                if cookie_file.is_some() {
                    store.persist().await?;
                }
                return Ok(store);
            }
        }

        anyhow::bail!(
            "No Quark cookie provided. Specify --quark-cookie / QUARK_COOKIE, or run `quarkdrive-webdav qr login --cookie-file <PATH>` to sign in."
        );
    }

    pub fn map(&self) -> Arc<DashMap<String, String>> {
        self.inner.clone()
    }

    pub fn format_cookie_header(&self) -> String {
        let mut pairs: Vec<(String, String)> = self
            .inner
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
            .into_iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// 遍历响应中的**全部** `Set-Cookie` 头并更新内存 Cookie，返回发生变化的键名列表。
    pub fn update_from_headers(&self, headers: &HeaderMap, accept_all: bool) -> Vec<String> {
        let mut changed = Vec::new();
        for value in headers.get_all(SET_COOKIE) {
            let Ok(raw) = value.to_str() else {
                continue;
            };
            let Some((k, v)) = parse_set_cookie(raw) else {
                continue;
            };
            if !accept_all && !self.inner.contains_key(&k) && !is_quark_auth_cookie(&k) {
                continue;
            }
            let should_update = self
                .inner
                .get(&k)
                .map(|existing| existing.value() != &v)
                .unwrap_or(true);
            if should_update {
                self.inner.insert(k.clone(), v);
                if !changed.contains(&k) {
                    changed.push(k);
                }
            }
        }
        changed
    }

    pub async fn persist(&self) -> anyhow::Result<()> {
        let Some(ref path) = self.file_path else {
            return Ok(());
        };
        let _guard = self.write_lock.lock().await;
        let content = self.format_cookie_header();
        save_raw_to_file(path, &content).await
    }

    pub async fn update_and_persist(&self, headers: &HeaderMap) {
        let changed = self.update_from_headers(headers, false);
        if changed.is_empty() {
            return;
        }
        info!(keys = ?changed, "quark cookie refreshed from response");
        if self.file_path.is_some() {
            if let Err(e) = self.persist().await {
                warn!(error = %e, "failed to persist refreshed quark cookie");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "quarkdrive_cookie_test_{}_{}_{}",
            std::process::id(),
            nanos,
            name
        ))
    }

    #[test]
    fn test_parse_cookie_str() {
        let raw = " __pus=abc==123 ; ; foo=bar; empty= ; =nokey; __puus=xyz ";
        let parsed = parse_cookie_str(raw);
        assert_eq!(
            parsed,
            vec![
                ("__pus".to_string(), "abc==123".to_string()),
                ("foo".to_string(), "bar".to_string()),
                ("__puus".to_string(), "xyz".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_set_cookie_variants() {
        assert_eq!(
            parse_set_cookie("__puus=new_val_123; Path=/; HttpOnly; Secure"),
            Some(("__puus".to_string(), "new_val_123".to_string()))
        );
        assert_eq!(
            parse_set_cookie("__puus=old; Max-Age=0; Path=/"),
            None
        );
        assert_eq!(
            parse_set_cookie("__puus=expired; path=/; MAX-AGE=0"),
            None
        );
        assert_eq!(
            parse_set_cookie("__puus=deleted; Path=/"),
            None
        );
        assert_eq!(parse_set_cookie("__puus=; Path=/"), None);
        assert_eq!(parse_set_cookie("invalid_cookie"), None);
    }

    #[test]
    fn test_update_from_headers_multiple_set_cookies() {
        let store = CookieStore::from_raw("__pus=old_pus; existing=1", None);

        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("unrelated=ignore_me; Path=/"),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("existing=1; Path=/"),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("__puus=fresh_puus_token; Path=/; HttpOnly"),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("__pus=new_pus; Path=/; HttpOnly"),
        );

        let changed = store.update_from_headers(&headers, false);
        assert_eq!(changed, vec!["__puus".to_string(), "__pus".to_string()]);
        assert_eq!(
            store.format_cookie_header(),
            "__pus=new_pus; __puus=fresh_puus_token; existing=1"
        );

        // 相同值重复更新不应返回变更
        let changed_again = store.update_from_headers(&headers, false);
        assert!(changed_again.is_empty());
    }

    #[tokio::test]
    async fn test_persist_and_load_or_init_priority() {
        let path = unique_temp_path("cookie.txt");
        let _ = tokio::fs::remove_file(&path).await;

        // 文件不存在时使用 cli_cookie 并自动落盘
        let store = CookieStore::load_or_init(
            Some("__puus=from_cli; __pus=p1".to_string()),
            Some(path.clone()),
        )
        .await
        .unwrap();
        assert_eq!(store.format_cookie_header(), "__pus=p1; __puus=from_cli");
        assert!(path.exists());

        // 更新并持久化
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("__puus=from_refresh; Path=/; HttpOnly"),
        );
        store.update_and_persist(&headers).await;

        // 文件已存在时应优先于 cli_cookie
        let reloaded = CookieStore::load_or_init(
            Some("__puus=stale_cli".to_string()),
            Some(path.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            reloaded.format_cookie_header(),
            "__pus=p1; __puus=from_refresh"
        );

        let _ = tokio::fs::remove_file(&path).await;
    }
}
