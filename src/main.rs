use std::env;
use std::path::PathBuf;
use std::sync::{Arc};
use std::time::Duration;
use anyhow::bail;
use clap::{Parser, Subcommand};
use dav_server::{memls::MemLs, DavHandler};
#[cfg(unix)]
use futures_util::stream::StreamExt;
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;
#[cfg(unix)]
use {signal_hook::consts::signal::*, signal_hook_tokio::Signals};

use cache::Cache;
use drive::*;
use vfs::QuarkDriveFileSystem;
use webdav::WebDavServer;

mod cache;
mod cookie;
mod prefetch;
mod qr;
mod drive;
mod vfs;
mod webdav;
use tokio::time::interval;

#[derive(Parser, Debug)]
#[command(name = "quarkdrive-webdav", about, version, author)]
#[command(args_conflicts_with_subcommands = true)]
struct Opt {
    /// Listen host
    #[arg(long, env = "HOST", default_value = "0.0.0.0")]
    host: String,
    /// Listen port
    #[arg(short, env = "PORT", default_value = "8080")]
    port: u16,

    ///  drive client_secret
    #[arg(long, env = "QUARK_COOKIE")]
    quark_cookie: Option<String>,

    /// Cookie file path for loading and persisting refreshed Quark cookies
    #[arg(long, env = "QUARK_COOKIE_FILE")]
    cookie_file: Option<PathBuf>,

    /// Periodic cookie keep-alive refresh interval in seconds (0 to disable)
    #[arg(long, env = "COOKIE_REFRESH_INTERVAL", default_value = "21600")]
    cookie_refresh_interval: u64,

    /// WebDAV authentication username
    #[arg(short = 'U', long, env = "WEBDAV_AUTH_USER")]
    auth_user: Option<String>,
    /// WebDAV authentication password
    #[arg(short = 'W', long, env = "WEBDAV_AUTH_PASSWORD")]
    auth_password: Option<String>,
    /// Automatically generate index.html
    #[arg(short = 'I', long)]
    auto_index: bool,
    /// Read/download buffer size in bytes, defaults to 10MB
    #[arg(short = 'S', long, default_value = "10485760")]
    read_buffer_size: usize,
    /// Upload buffer size in bytes, defaults to 16MB
    #[arg(long, default_value = "16777216")]
    upload_buffer_size: usize,
    /// Directory entries cache size
    #[arg(long, default_value = "1000")]
    cache_size: u64,
    /// Directory entries cache expiration time in seconds
    #[arg(long, default_value = "600")]
    cache_ttl: u64,
    /// 分块预取缓存的上限（MB）。见 prefetch.rs：播放器每隔十几秒换一条连接，
    /// 缓存配合单飞去重让新连接能命中上一条已经拉回（或在途）的块，实测把上游
    /// 放大比从 1.91× 压到 1.41×。
    /// 内存换带宽——远程播放（受家宽上行限制）时这笔买卖尤其划算。
    #[arg(long, env = "CHUNK_CACHE_MB", default_value = "128")]
    chunk_cache_mb: u64,
    /// Root directory path
    #[arg(long, env = "WEBDAV_ROOT", default_value = "/")]
    root: String,
    /// Delete file permanently instead of trashing it
    #[arg(long)]
    no_trash: bool,
    /// Enable read only mode
    #[arg(long)]
    read_only: bool,
    /// TLS certificate file path
    #[arg(long, env = "TLS_CERT")]
    tls_cert: Option<PathBuf>,
    /// TLS private key file path
    #[arg(long, env = "TLS_KEY")]
    tls_key: Option<PathBuf>,
    /// Prefix to be stripped off when handling request.
    #[arg(long, env = "WEBDAV_STRIP_PREFIX")]
    strip_prefix: Option<String>,
    /// Enable debug log
    #[arg(long)]
    debug: bool,
    /// Disable self auto upgrade
    #[arg(long)]
    no_self_upgrade: bool,
    /// Skip uploading same size file
    #[arg(long)]
    skip_upload_same_size: bool,
    /// Prefer downloading using HTTP protocol
    #[arg(long)]
    prefer_http_download: bool,
    /// Enable 302 redirect when possible
    #[arg(long)]
    redirect: bool,

    #[command(subcommand)]
    subcommands: Option<Commands>,

    #[arg(long, env = "REFRESH_CACHE_SECS_INTERVAL", default_value = "300")]
    refresh_cache_secs_interval: u64,

    /// Max seconds to wait for upload completion before returning early to client.
    /// If upload is still in progress after this timeout, return success to avoid
    /// client timeout while upload continues in the background.
    /// Set to 0 to wait indefinitely. Defaults to 280 seconds.
    #[arg(long, env = "UPLOAD_WAIT_TIMEOUT", default_value = "280")]
    upload_wait_timeout: u64,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Scan QRCode
    #[command(subcommand)]
    Qr(QrCommand),
}

#[derive(Subcommand, Debug)]
enum QrCommand {
    /// Scan QRCode login to obtain and optionally save Quark cookie
    Login {
        /// File path to save the obtained Quark cookie
        #[arg(long, env = "QUARK_COOKIE_FILE")]
        cookie_file: Option<PathBuf>,
        /// Timeout in seconds while waiting for scan confirmation
        #[arg(long, default_value = "180")]
        timeout: u64,
    },
    /// Generate a QRCode for Quark login
    Generate,
    /// Query the QRCode login result
    #[command(arg_required_else_help = true)]
    Query {
        /// Token returned by `qr generate`
        #[arg(long)]
        token: String,
        /// Request ID returned by `qr generate`
        #[arg(long)]
        request_id: String,
        /// File path to save the obtained Quark cookie on confirmation
        #[arg(long, env = "QUARK_COOKIE_FILE")]
        cookie_file: Option<PathBuf>,
    },
}

pub fn start_periodic_invalidate(cache: Arc<Cache>, secs: u64) {
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(secs));
        loop {
            ticker.tick().await;
            cache.invalidate_all();
        }
    });
}

pub fn start_periodic_cookie_refresh(drive: QuarkDrive, secs: u64) {
    if secs == 0 {
        return;
    }
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(secs));
        let mut first = true;
        loop {
            ticker.tick().await;
            match drive.keep_alive().await {
                Ok(()) => {
                    if first {
                        info!("quark cookie keep-alive succeeded");
                        first = false;
                    } else {
                        debug!("quark cookie keep-alive succeeded");
                    }
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "quark cookie keep-alive failed; cookie may have expired, run `quarkdrive-webdav qr login` to re-authenticate"
                    );
                }
            }
        }
    });
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let opt = Opt::parse();
    if env::var("RUST_LOG").is_err() {
        if opt.debug {
            unsafe { env::set_var("RUST_LOG", "quarkdrive_webdav=debug,reqwest=debug"); }
        } else {
            unsafe { env::set_var("RUST_LOG", "quarkdrive_webdav=info,reqwest=warn"); }
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_timer(tracing_subscriber::fmt::time::time())
        .init();

    if let Some(subcmd) = opt.subcommands {
        let qr_client = qr::QrLoginClient::new()?;
        match subcmd {
            Commands::Qr(QrCommand::Login {
                cookie_file,
                timeout,
            }) => {
                let cookie_str = qr_client
                    .login_interactive(timeout, cookie_file.as_deref())
                    .await?;
                if cookie_file.is_none() {
                    println!("{}", cookie_str);
                }
            }
            Commands::Qr(QrCommand::Generate) => {
                let session = qr_client.generate().await?;
                let qr_art = qr::render_qr_terminal(&session.qr_url)?;
                println!("{}", qr_art);
                println!("token: {}", session.token);
                println!("request_id: {}", session.request_id);
                println!("qr_url: {}", session.qr_url);
                println!(
                    "query: quarkdrive-webdav qr query --token {} --request-id {}",
                    session.token, session.request_id
                );
            }
            Commands::Qr(QrCommand::Query {
                token,
                request_id,
                cookie_file,
            }) => match qr_client.query(&token, &request_id).await? {
                qr::QrPollStatus::Pending => {
                    println!("PENDING: waiting for QR code scan");
                }
                qr::QrPollStatus::Scanned => {
                    println!("SCANNED: waiting for confirmation in Quark App");
                }
                qr::QrPollStatus::Confirmed(st) => {
                    let cookies = qr_client.exchange_service_ticket(&st).await?;
                    let cookie_str = qr::format_cookie_map(&cookies);
                    if let Some(ref path) = cookie_file {
                        cookie::save_raw_to_file(path, &cookie_str).await?;
                        eprintln!("Cookie 已保存到: {}", path.display());
                    }
                    println!("{}", cookie_str);
                }
                qr::QrPollStatus::Expired => {
                    println!("EXPIRED: QR code has expired");
                }
                qr::QrPollStatus::Cancelled => {
                    println!("CANCELLED: login was cancelled");
                }
                qr::QrPollStatus::Failed { status, message } => {
                    println!("FAILED: status={} message={}", status, message);
                }
            },
        }
        return Ok(());
    }

    let cookie_store = cookie::CookieStore::load_or_init(opt.quark_cookie, opt.cookie_file.clone())
        .await?;
    let drive_config = DriveConfig {
        api_base_url: "https://drive.quark.cn".to_string(),
        cookie: cookie_store.map(),
        cookie_file: opt.cookie_file,
    };
    let auth_user = opt.auth_user;
    let auth_password = opt.auth_password;
    if (auth_user.is_some() && auth_password.is_none())
        || (auth_user.is_none() && auth_password.is_some())
    {
        bail!("auth-user and auth-password must be specified together.");
    }

    let tls_config = match (opt.tls_cert, opt.tls_key) {
        (Some(cert), Some(key)) => Some((cert, key)),
        (None, None) => None,
        _ => bail!("tls-cert and tls-key must be specified together."),
    };
    let drive = QuarkDrive::new(drive_config)?;
    let mut fs = QuarkDriveFileSystem::new(drive, opt.root, opt.cache_size, opt.cache_ttl)?;
    fs.set_no_trash(opt.no_trash)
        .set_read_only(opt.read_only)
        .set_upload_buffer_size(opt.upload_buffer_size)
        .set_skip_upload_same_size(opt.skip_upload_same_size)
        .set_prefer_http_download(opt.prefer_http_download)
        .set_upload_wait_timeout(opt.upload_wait_timeout)
        .set_chunk_cache_bytes(opt.chunk_cache_mb * 1024 * 1024);
    let cache = Arc::new(fs.dir_cache.clone());
    start_periodic_invalidate(cache.clone(), opt.refresh_cache_secs_interval);
    start_periodic_cookie_refresh(fs.drive.clone(), opt.cookie_refresh_interval);
    let fs_for_browser = fs.clone();
    let strip_prefix = opt.strip_prefix.clone();
    let mut dav_server_builder = DavHandler::builder()
        .filesystem(Box::new(fs))
        .locksystem(MemLs::new())
        .read_buf_size(opt.read_buffer_size)
        .autoindex(opt.auto_index)
        .redirect(opt.redirect);
    if let Some(prefix) = opt.strip_prefix {
        dav_server_builder = dav_server_builder.strip_prefix(prefix);
    }

    let dav_server = dav_server_builder.build_handler();
    debug!(
        read_buffer_size = opt.read_buffer_size,
        auto_index = opt.auto_index,
        "webdav handler initialized"
    );

    let server = WebDavServer {
        host: opt.host,
        port: opt.port,
        auth_user,
        auth_password,
        tls_config,
        handler: dav_server,
        fs: fs_for_browser,
        strip_prefix,
    };

    #[cfg(not(unix))]
    server.serve().await?;
    #[cfg(unix)]
    {
        let signals = Signals::new([SIGHUP])?;
        let handle = signals.handle();
        let signals_task = tokio::spawn(handle_signals(signals, cache));

        server.serve().await?;

        // Terminate the signal stream.
        handle.close();
        signals_task.await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn handle_signals(mut signals: Signals, dir_cache: Arc<Cache>) {
    while let Some(signal) = signals.next().await {
        match signal {
            SIGHUP => {
                dir_cache.invalidate_all();
                info!("directory cache invalidated by SIGHUP");
            }
            _ => unreachable!(),
        }
    }
}
