use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, LOCATION, ORIGIN, REFERER};
use serde::Deserialize;
use tracing::{debug, warn};

const CAS_BASE_URL: &str = "https://uop.quark.cn/cas/ajax";
const PAN_ACCOUNT_INFO_URL: &str = "https://pan.quark.cn/account/info";
const DRIVE_CONFIG_URL: &str =
    "https://drive.quark.cn/1/clouddrive/config?pr=ucpro&fr=pc&uc_param_str=";
const DRIVE_MEMBER_URL: &str = "https://drive.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&uc_param_str=&fetch_subscribe=true&_ch=home&fetch_identity=true";

const CLIENT_ID: &str = "532";
const QR_API_VERSION: &str = "1.2";

const ORIGIN_VALUE: &str = "https://pan.quark.cn";
const REFERER_VALUE: &str = "https://pan.quark.cn/";
const PC_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.4-b478491100 Safari/537.36 Channel/pckk_other_ch";

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct QrSession {
    pub token: String,
    pub request_id: String,
    pub qr_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrPollStatus {
    Pending,
    Scanned,
    Confirmed(String),
    Expired,
    Cancelled,
    Failed { status: i64, message: String },
}

#[derive(Debug, Deserialize)]
struct CasResponse {
    status: i64,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    data: Option<CasData>,
}

#[derive(Debug, Deserialize)]
struct CasData {
    #[serde(default)]
    members: Option<CasMembers>,
}

#[derive(Debug, Deserialize)]
struct CasMembers {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    service_ticket: Option<String>,
}

/// 生成 RFC 4122 v4 格式的 `request_id`（不额外引入 uuid 依赖）。
pub fn generate_request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let seq = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{nanos}-{pid}-{seq}");
    let mut bytes = md5::compute(seed.as_bytes()).0;
    // 设置 UUID version = 4 与 RFC 4122 variant = 10xx
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

pub fn build_qr_url(token: &str) -> String {
    format!(
        "https://su.quark.cn/4_eMHBJ?token={}&client_id={}&ssb=weblogin&uc_param_str=&uc_biz_str=S%3Acustom%7COPT%3ASAREA%400%7COPT%3AIMMERSIVE%401%7COPT%3ABACK_BTN_STYLE%400",
        token, CLIENT_ID
    )
}

pub fn render_qr_terminal(url: &str) -> anyhow::Result<String> {
    let code = qrcode::QrCode::new(url.as_bytes()).context("failed to encode QR code")?;
    let rendered = code
        .render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .build();
    Ok(rendered)
}

pub fn format_cookie_map(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_cas_poll_response(resp: CasResponse) -> anyhow::Result<QrPollStatus> {
    match resp.status {
        2000000 => {
            let st = resp
                .data
                .and_then(|d| d.members)
                .and_then(|m| m.service_ticket)
                .filter(|s| !s.is_empty())
                .context("CAS returned 2000000 but service_ticket is missing")?;
            Ok(QrPollStatus::Confirmed(st))
        }
        50004001 => Ok(QrPollStatus::Pending),
        50004003 => Ok(QrPollStatus::Scanned),
        50004002 => Ok(QrPollStatus::Expired),
        50004004 => Ok(QrPollStatus::Cancelled),
        status => Ok(QrPollStatus::Failed {
            status,
            message: resp.message.unwrap_or_default(),
        }),
    }
}

pub struct QrLoginClient {
    client: reqwest::Client,
}

impl QrLoginClient {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(PC_UA)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .context("failed to build HTTP client for QR login")?;
        Ok(Self { client })
    }

    pub async fn generate(&self) -> anyhow::Result<QrSession> {
        let request_id = generate_request_id();
        let url = format!("{}/getTokenForQrcodeLogin", CAS_BASE_URL);
        let resp: CasResponse = self
            .client
            .get(&url)
            .query(&[
                ("client_id", CLIENT_ID),
                ("v", QR_API_VERSION),
                ("request_id", request_id.as_str()),
            ])
            .send()
            .await
            .context("failed to request QR login token")?
            .error_for_status()
            .context("QR login token endpoint returned HTTP error")?
            .json()
            .await
            .context("failed to parse QR login token response")?;

        if resp.status != 2000000 {
            bail!(
                "getTokenForQrcodeLogin failed (status={}): {}",
                resp.status,
                resp.message.unwrap_or_default()
            );
        }

        let token = resp
            .data
            .and_then(|d| d.members)
            .and_then(|m| m.token)
            .filter(|t| !t.is_empty())
            .context("getTokenForQrcodeLogin response missing token")?;

        let qr_url = build_qr_url(&token);
        Ok(QrSession {
            token,
            request_id,
            qr_url,
        })
    }

    pub async fn query(&self, token: &str, request_id: &str) -> anyhow::Result<QrPollStatus> {
        let url = format!("{}/getServiceTicketByQrcodeToken", CAS_BASE_URL);
        let resp: CasResponse = self
            .client
            .get(&url)
            .query(&[
                ("client_id", CLIENT_ID),
                ("v", QR_API_VERSION),
                ("token", token),
                ("request_id", request_id),
            ])
            .send()
            .await
            .context("failed to poll QR login status")?
            .error_for_status()
            .context("QR login poll endpoint returned HTTP error")?
            .json()
            .await
            .context("failed to parse QR login poll response")?;

        parse_cas_poll_response(resp)
    }

    async fn get_collect_cookies(
        &self,
        url: &str,
        cookies: &mut BTreeMap<String, String>,
        max_hops: usize,
    ) -> anyhow::Result<reqwest::Response> {
        let mut current_url = reqwest::Url::parse(url)?;
        for hop in 0..=max_hops {
            let mut headers = HeaderMap::new();
            headers.insert(ORIGIN, HeaderValue::from_static(ORIGIN_VALUE));
            headers.insert(REFERER, HeaderValue::from_static(REFERER_VALUE));
            if !cookies.is_empty() {
                let cookie_str = format_cookie_map(cookies);
                if let Ok(val) = HeaderValue::from_str(&cookie_str) {
                    headers.insert(COOKIE, val);
                }
            }

            let res = self
                .client
                .get(current_url.clone())
                .headers(headers)
                .send()
                .await
                .with_context(|| format!("failed to GET {}", current_url))?;

            for value in res.headers().get_all(reqwest::header::SET_COOKIE) {
                if let Ok(raw) = value.to_str() {
                    if let Some((k, v)) = crate::cookie::parse_set_cookie(raw) {
                        debug!(cookie_key = %k, "collected cookie during ticket exchange");
                        cookies.insert(k, v);
                    }
                }
            }

            if res.status().is_redirection() && hop < max_hops {
                if let Some(loc) = res.headers().get(LOCATION).and_then(|v| v.to_str().ok()) {
                    current_url = current_url.join(loc)?;
                    continue;
                }
            }

            return Ok(res);
        }

        bail!("too many redirects while exchanging service_ticket");
    }

    pub async fn exchange_service_ticket(
        &self,
        service_ticket: &str,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let mut cookies = BTreeMap::new();

        // 第 1 步：用 service_ticket 换取 pan.quark.cn 基础登录态 Cookie
        let info_url = format!("{}?st={}&lw=scan", PAN_ACCOUNT_INFO_URL, service_ticket);
        self.get_collect_cookies(&info_url, &mut cookies, 5).await?;

        // 第 2 步：预热 drive.quark.cn 接口，促使服务端签发 __puus
        if let Err(e) = self
            .get_collect_cookies(DRIVE_CONFIG_URL, &mut cookies, 5)
            .await
        {
            warn!(error = %e, "failed to prime drive config endpoint during login");
        }
        match self
            .get_collect_cookies(DRIVE_MEMBER_URL, &mut cookies, 5)
            .await
        {
            Ok(res) if !res.status().is_success() => {
                warn!(status = %res.status(), "drive member endpoint returned non-success during login");
            }
            Err(e) => {
                warn!(error = %e, "failed to prime drive member endpoint during login");
            }
            Ok(_) => {}
        }

        if cookies.is_empty() {
            bail!("service_ticket exchange succeeded but no cookies were returned");
        }

        if !cookies.contains_key("__puus") {
            warn!("__puus cookie was not returned during login; subsequent API calls may still trigger it");
        }

        Ok(cookies)
    }

    pub async fn login_interactive(
        &self,
        timeout_secs: u64,
        cookie_file: Option<&Path>,
    ) -> anyhow::Result<String> {
        let session = self.generate().await?;
        let qr_art = render_qr_terminal(&session.qr_url)?;

        eprintln!("请使用手机夸克 App 扫描下方二维码登录：\n");
        eprintln!("{}", qr_art);
        eprintln!("\n二维码链接: {}", session.qr_url);
        eprintln!("等待扫码中（超时时间 {} 秒）...\n", timeout_secs);

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut notified_scanned = false;

        loop {
            if Instant::now() >= deadline {
                bail!("QR login timed out after {} seconds", timeout_secs);
            }

            tokio::time::sleep(Duration::from_secs(2)).await;

            match self.query(&session.token, &session.request_id).await? {
                QrPollStatus::Pending => {}
                QrPollStatus::Scanned => {
                    if !notified_scanned {
                        eprintln!("已扫码，请在手机夸克 App 上点击确认登录...");
                        notified_scanned = true;
                    }
                }
                QrPollStatus::Confirmed(st) => {
                    eprintln!("登录已确认，正在换取 Cookie...");
                    let cookies = self.exchange_service_ticket(&st).await?;
                    let cookie_str = format_cookie_map(&cookies);
                    if let Some(path) = cookie_file {
                        crate::cookie::save_raw_to_file(path, &cookie_str).await?;
                        eprintln!("Cookie 已保存到: {}", path.display());
                    }
                    return Ok(cookie_str);
                }
                QrPollStatus::Expired => bail!("二维码已过期，请重新运行 qr login"),
                QrPollStatus::Cancelled => bail!("用户已取消登录"),
                QrPollStatus::Failed { status, message } => {
                    bail!("扫码登录失败 (status={}): {}", status, message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_request_id_format_and_uniqueness() {
        let id1 = generate_request_id();
        let id2 = generate_request_id();
        assert_eq!(id1.len(), 36);
        assert_eq!(id1.as_bytes()[8], b'-');
        assert_eq!(id1.as_bytes()[13], b'-');
        assert_eq!(id1.as_bytes()[18], b'-');
        assert_eq!(id1.as_bytes()[23], b'-');
        assert_eq!(id1.as_bytes()[14], b'4');
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_build_qr_url() {
        let url = build_qr_url("tok123");
        assert!(url.contains("token=tok123"));
        assert!(url.contains("client_id=532"));
        assert!(url.contains("ssb=weblogin"));
    }

    #[test]
    fn test_render_qr_terminal() {
        let url = build_qr_url("tok123");
        let rendered = render_qr_terminal(&url).unwrap();
        assert!(!rendered.is_empty());
        assert!(rendered.lines().count() > 5);
    }

    #[test]
    fn test_parse_cas_poll_response_statuses() {
        let confirmed = parse_cas_poll_response(CasResponse {
            status: 2000000,
            message: Some("ok".to_string()),
            data: Some(CasData {
                members: Some(CasMembers {
                    token: None,
                    service_ticket: Some("st_abc".to_string()),
                }),
            }),
        })
        .unwrap();
        assert_eq!(confirmed, QrPollStatus::Confirmed("st_abc".to_string()));

        assert_eq!(
            parse_cas_poll_response(CasResponse {
                status: 50004001,
                message: None,
                data: None,
            })
            .unwrap(),
            QrPollStatus::Pending
        );
        assert_eq!(
            parse_cas_poll_response(CasResponse {
                status: 50004002,
                message: None,
                data: None,
            })
            .unwrap(),
            QrPollStatus::Expired
        );
        assert_eq!(
            parse_cas_poll_response(CasResponse {
                status: 50004003,
                message: None,
                data: None,
            })
            .unwrap(),
            QrPollStatus::Scanned
        );
        assert_eq!(
            parse_cas_poll_response(CasResponse {
                status: 50004004,
                message: None,
                data: None,
            })
            .unwrap(),
            QrPollStatus::Cancelled
        );
        assert_eq!(
            parse_cas_poll_response(CasResponse {
                status: 999999,
                message: Some("boom".to_string()),
                data: None,
            })
            .unwrap(),
            QrPollStatus::Failed {
                status: 999999,
                message: "boom".to_string(),
            }
        );
    }
}
