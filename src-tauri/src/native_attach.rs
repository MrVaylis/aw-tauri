//! Отдельный desktop shell для явно выбранного engine без запуска legacy writer.

#[cfg(feature = "native-only")]
use aw_client_native::native::valid_profile_id;
#[cfg(not(feature = "native-only"))]
use aw_client_rust::native::valid_profile_id;
use aw_config::{resolve_native_runtime, Category, DesktopDefaults, Environment};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError},
    Arc, Mutex,
};
use std::thread::JoinHandle;
use std::time::Duration;
use tauri::{
    menu::{Menu, MenuItem, Submenu},
    webview::{DownloadEvent, NewWindowResponse, WebviewWindowBuilder},
    AppHandle, Manager, RunEvent, Url, WebviewUrl, WindowEvent,
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tauri_plugin_updater::{Update, UpdaterExt};

const NATIVE_WINDOW: &str = "native-dashboard";
const PROFILE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const MAX_INFO_BYTES: u64 = 64 * 1024;

fn desktop_defaults() -> io::Result<DesktopDefaults> {
    let missing = || io::Error::other("Native desktop directory unavailable");
    #[cfg(windows)]
    {
        let defaults = DesktopDefaults::windows(::dirs::data_local_dir().ok_or_else(missing)?);
        Ok(match ::dirs::data_dir() {
            Some(roaming) => defaults.with_legacy_data_base(roaming),
            None => defaults,
        })
    }
    #[cfg(target_os = "linux")]
    return Ok(DesktopDefaults::linux(
        ::dirs::data_dir().ok_or_else(missing)?,
        ::dirs::config_dir().ok_or_else(missing)?,
        ::dirs::cache_dir().ok_or_else(missing)?,
    ));
    #[cfg(target_os = "macos")]
    {
        let data = ::dirs::data_dir().ok_or_else(missing)?;
        let logs = data.parent().ok_or_else(missing)?.join("Logs");
        Ok(DesktopDefaults::macos(
            data,
            ::dirs::cache_dir().ok_or_else(missing)?,
            logs,
        ))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    Err(missing())
}

// AW_PROFILE выбирает пространство путей. Идентификатор базы подтверждает
// только Engine, поэтому локальное хранилище разделено ещё и по этому ID.
fn webview_directory(
    defaults: &DesktopDefaults,
    env: &Environment,
    id: &str,
) -> Result<PathBuf, aw_config::Error> {
    if !valid_profile_id(id) {
        return Err(aw_config::Error::InvalidName);
    }
    let profile = env.profile.as_deref().unwrap_or_else(|| {
        if crate::release_version::bundle_version().is_some_and(|v| v.ends_with("-research")) {
            "research"
        } else {
            crate::DEFAULT_PROFILE
        }
    });
    let paths = resolve_native_runtime(defaults, env, profile)?;
    let mut directory = paths.roots().get(Category::Cache).path().to_owned();
    for component in ["aw-tauri", id] {
        directory.push(component);
        match directory.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !meta.is_symlink() => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT != 0
                    {
                        return Err(aw_config::Error::RedirectedPath);
                    }
                }
            }
            Ok(_) => return Err(aw_config::Error::WrongFileType),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(aw_config::Error::Io {
                    operation: "WebView directory",
                    source,
                })
            }
        }
    }
    Ok(directory)
}

fn valid_version(version: &str) -> bool {
    (1..=96).contains(&version.len())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

#[derive(Deserialize)]
struct AttachInfo {
    api_version: String,
    mode: String,
    product_version: String,
    durable_writes: bool,
    profile_id: Option<String>,
    embedded_webui: bool,
    webui_build_id: String,
}

impl AttachInfo {
    fn matches(&self, profile_id: &str, version: &str) -> bool {
        self.api_version == "v1"
            && self.mode == "durable"
            && self.durable_writes
            && self.embedded_webui
            && self.profile_id.as_deref() == Some(profile_id)
            && valid_version(version)
            && self.product_version == version
            && !self.webui_build_id.is_empty()
    }
}

// Одна проверка читает все поля совместимости из одного ответа выбранного
// профиля; отдельная проверка версии могла бы обратиться к другому Engine.
struct AttachProbe {
    client: Client,
    endpoint: reqwest::Url,
    profile_id: String,
    version: &'static str,
}

impl AttachProbe {
    fn new(port: u16, profile_id: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if port == 0 || !valid_profile_id(profile_id) {
            return Err(io::Error::other("Invalid native endpoint or profile ID").into());
        }
        let version = crate::release_version::bundle_version()
            .map(|value| value.strip_prefix('v').unwrap_or(value))
            .filter(|value| !value.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        if !valid_version(version) {
            return Err(io::Error::other("Product version is incompatible with WebUI").into());
        }
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .pool_max_idle_per_host(0)
                .connect_timeout(Duration::from_secs(1))
                .timeout(Duration::from_secs(5))
                .build()?,
            endpoint: reqwest::Url::parse(&format!(
                "http://127.0.0.1:{port}/api/v1/version-bound/info"
            ))?,
            profile_id: profile_id.to_owned(),
            version,
        })
    }

    fn verify(&self) -> Result<String, Box<dyn std::error::Error>> {
        let response = self
            .client
            .get(self.endpoint.clone())
            .header("X-AW-Profile-Id", self.profile_id.as_str())
            .header("X-AW-Product-Version", self.version)
            .send()?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(io::Error::other(
                "Engine requires bearer authentication, which native attach does not provide",
            )
            .into());
        }
        if response.status() != reqwest::StatusCode::OK {
            return Err(io::Error::other("Native engine info request rejected").into());
        }
        let mut versions = response.headers().get_all("X-AW-Product-Version").iter();
        if versions.next().and_then(|value| value.to_str().ok()) != Some(self.version)
            || versions.next().is_some()
        {
            return Err(io::Error::other("Native engine version pin was not acknowledged").into());
        }
        let mut bytes = Vec::new();
        response.take(MAX_INFO_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_INFO_BYTES {
            return Err(io::Error::other("Native engine info response exceeds limit").into());
        }
        let info: AttachInfo = serde_json::from_slice(&bytes)?;
        if !info.matches(&self.profile_id, self.version)
            || option_env!("AW_WEBUI_BUILD_ID").is_some_and(|id| id != info.webui_build_id)
        {
            return Err(
                io::Error::other("Native engine version, profile or capabilities differ").into(),
            );
        }
        Ok(info.webui_build_id)
    }
}

fn same_origin(url: &Url, port: u16) -> bool {
    url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.port_or_known_default() == Some(port)
        && url.username().is_empty()
        && url.password().is_none()
}

fn dashboard_navigation(url: &Url, port: u16) -> bool {
    same_origin(url, port) && !matches!(url.path().split('/').nth(1), Some("api" | "_app"))
}

fn export_url(url: &Url, port: u16) -> bool {
    url.scheme() == "blob" && Url::parse(url.path()).is_ok_and(|inner| same_origin(&inner, port))
}

// Это отдельная поставка оболочки. Установщик native runtime содержит только
// Engine и Agent, его update-manifest.json не подходит плагину Tauri.
const UPDATE_FEED: &str =
    "https://github.com/MrVaylis/activitywatch/releases/latest/download/latest.json";
const CHECK_UPDATE: &str = "native-check-update";
type VerifiedUpdate = (Update, Vec<u8>);

fn minisign_key(encoded: &str) -> Option<[u8; 32]> {
    let envelope = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
    let mut lines = envelope.lines();
    lines.next()?.strip_prefix("untrusted comment: ")?;
    let packet = STANDARD.decode(lines.next()?).ok()?;
    if lines.next().is_some() || packet.len() != 42 || &packet[..2] != b"Ed" {
        return None;
    }
    // Комментарий и ID ключа могут отличаться при том же материале.
    packet[10..].try_into().ok()
}

fn configure_updates(context: &mut tauri::Context<tauri::Wry>, version: &str) -> bool {
    let legacy = context.config_mut().plugins.0.remove("updater");
    let Some(key) = option_env!("AW_NATIVE_TAURI_UPDATER_PUBLIC_KEY") else {
        return false;
    };
    let old_key = legacy
        .as_ref()
        .and_then(|v| v.get("pubkey")?.as_str())
        .and_then(minisign_key);
    if !cfg!(all(windows, target_arch = "x86_64"))
        || context.config().identifier != "net.activitywatch.tauri"
        || crate::updates_disabled_via_env()
        || crate::release_version::bundle_version().is_none()
        || version != context.package_info().version.to_string()
        || version.to_ascii_lowercase().contains("research")
        || option_env!("AW_RESEARCH_EDITION") == Some("true")
        || old_key.is_none()
        || minisign_key(key).is_none_or(|value| Some(value) == old_key)
    {
        return false;
    }
    context.config_mut().plugins.0.insert(
        "updater".into(),
        serde_json::json!({"endpoints": [UPDATE_FEED], "pubkey": key}),
    );
    true
}

fn shell_asset(url: &Url, version: &str) -> bool {
    let Some(path) = url
        .as_str()
        .strip_prefix("https://github.com/MrVaylis/activitywatch/releases/download/")
    else {
        return false;
    };
    let Some((tag, file)) = path.split_once('/') else {
        return false;
    };
    valid_version(version)
        && !version.to_ascii_lowercase().contains("research")
        && tag.strip_prefix('v').unwrap_or(tag) == version
        && ["exe", "msi", "nsis.zip", "msi.zip"].iter().any(|ext| {
            [version, tag]
                .iter()
                .any(|v| file == format!("activitywatch-tauri-{v}-windows-x86_64.{ext}"))
        })
}

async fn check_update(
    app: &AppHandle,
    stopping: &AtomicBool,
) -> Result<Option<VerifiedUpdate>, Box<dyn std::error::Error + Send + Sync>> {
    let updater = app
        .updater_builder()
        .version_comparator(|current, release| release.version.cmp_precedence(&current).is_gt())
        .restart_after_install(false)
        // К моменту установки run_return уже выполнил очистку Tauri.
        .on_before_exit(|| {})
        .configure_client(|client| client.https_only(true).timeout(Duration::from_secs(120)))
        .build()?;
    let Some(update) = updater.check().await? else {
        if !stopping.load(Ordering::Acquire) {
            app.dialog()
                .message("Обновлений оболочки нет.")
                .show(|_| {});
        }
        return Ok(None);
    };
    if !shell_asset(&update.download_url, &update.version) || update.signature.trim().is_empty() {
        return Err(io::Error::other("Unexpected shell update artifact").into());
    }
    if stopping.load(Ordering::Acquire) {
        return Ok(None);
    }
    let prompt = format!(
        "Обновить оболочку до {} и закрыть окно? Для следующего подключения потребуется Engine \
         этой же версии. Оболочка не обновляет Engine и Agent.",
        update.version
    );
    let dialog = app.clone();
    let approved = tauri::async_runtime::spawn_blocking(move || {
        dialog
            .dialog()
            .message(prompt)
            .buttons(MessageDialogButtons::OkCancel)
            .blocking_show()
    })
    .await?;
    if !approved || stopping.load(Ordering::Acquire) {
        return Ok(None);
    }
    // download возвращает байты только после проверки подписи minisign.
    let bytes = update.download(|_, _| {}, || {}).await?;
    Ok(Some((update, bytes)))
}

fn update_menu(
    app: &AppHandle,
    stopping: Arc<AtomicBool>,
    ready: mpsc::Sender<VerifiedUpdate>,
) -> tauri::Result<()> {
    let item = MenuItem::with_id(
        app,
        CHECK_UPDATE,
        "Проверить обновления оболочки…",
        true,
        None::<&str>,
    )?;
    let menu = Submenu::with_items(app, "ActivityWatch", true, &[&item])?;
    app.set_menu(Menu::with_items(app, &[&menu])?)?;
    let busy = Arc::new(AtomicBool::new(false));
    app.on_menu_event(move |app, event| {
        if event.id().0 != CHECK_UPDATE
            || stopping.load(Ordering::Acquire)
            || busy.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let (app, stopping, busy, ready) =
            (app.clone(), stopping.clone(), busy.clone(), ready.clone());
        tauri::async_runtime::spawn(async move {
            match check_update(&app, &stopping).await {
                Ok(Some(verified)) => {
                    // Закрытие окна или потеря Engine отменяют запоздавшую установку.
                    if !stopping.swap(true, Ordering::AcqRel) && ready.send(verified).is_ok() {
                        app.exit(0);
                    }
                }
                Err(_) if !stopping.load(Ordering::Acquire) => {
                    app.dialog()
                        .message("Не удалось получить или проверить подписанное обновление.")
                        .show(|_| {});
                }
                _ => {}
            }
            busy.store(false, Ordering::Release);
        });
    });
    Ok(())
}

// Внешний Engine может исчезнуть или сменить профиль после открытия окна.
// Одна ошибка завершает attach; автоматического переключения профиля нет.
fn monitor_profile(
    stop: &Receiver<()>,
    interval: Duration,
    stopping: &AtomicBool,
    verify: impl Fn() -> bool,
    on_invalid: impl FnOnce(),
) -> bool {
    loop {
        match stop.recv_timeout(interval) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return true,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if stopping.load(Ordering::Acquire) {
            return true;
        }
        if !verify() {
            if stopping.swap(true, Ordering::AcqRel) {
                return true;
            }
            on_invalid();
            return false;
        }
    }
}

pub fn run_native_attach(port: u16, profile_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let probe = AttachProbe::new(port, profile_id)?;
    let data_directory =
        webview_directory(&desktop_defaults()?, &Environment::capture()?, profile_id)?;
    let build_id = probe.verify().map_err(|error| {
        io::Error::other(format!("Native desktop requires the same product version, durable v1 engine, embedded WebUI and selected profile: {error}"))
    })?;
    let url = Url::parse(&format!("http://127.0.0.1:{port}/"))?;
    let script = format!(
        "if (window === window.top && location.origin === {}) {{
            Object.defineProperties(globalThis, {{
                __AW_NATIVE_PROFILE_ID: {{ value: {} }},
                __AW_NATIVE_PRODUCT_VERSION: {{ value: {} }}
            }});
        }}",
        serde_json::to_string(&url.origin().ascii_serialization())?,
        serde_json::to_string(profile_id)?,
        serde_json::to_string(probe.version)?,
    );
    let stopping = Arc::new(AtomicBool::new(false));
    let monitor_stopping = Arc::clone(&stopping);
    let window_stopping = Arc::clone(&stopping);
    let event_stopping = Arc::clone(&stopping);
    let (stop_tx, stop_rx) = mpsc::channel();
    let event_stop_tx = stop_tx.clone();
    let (monitor_tx, monitor_rx) = mpsc::sync_channel(1);
    let (ready_tx, ready_rx) = mpsc::channel();
    let update_stopping = stopping.clone();
    let mut context = tauri::generate_context!();
    // В режиме подключения окна определяет только этот код.
    context.config_mut().app.windows.clear();
    let updates = configure_updates(&mut context, probe.version);
    // Уникальная метка не входит в capabilities legacy main/module-alert.
    // Диалог и обновление вызываются только Rust-кодом из системного меню.
    let mut builder = tauri::Builder::default();
    if updates {
        builder = builder
            .plugin(tauri_plugin_dialog::init())
            .plugin(tauri_plugin_updater::Builder::new().build());
    }
    let open = move |app: &tauri::App| -> Result<JoinHandle<bool>, Box<dyn std::error::Error>> {
        if updates {
            update_menu(app.handle(), update_stopping, ready_tx)?;
        }
        let destinations = Mutex::new(crate::downloads::Destinations::default());
        WebviewWindowBuilder::new(app, NATIVE_WINDOW, WebviewUrl::External(url))
            .title("ActivityWatch — native profile")
            .inner_size(1000.0, 720.0)
            .data_directory(data_directory)
            .incognito(cfg!(target_os = "macos"))
            // WebView2 обрабатывает масштабирование без разрешения IPC для внешней страницы.
            .zoom_hotkeys_enabled(cfg!(windows))
            .initialization_script(&script)
            .on_navigation(move |target| dashboard_navigation(target, port))
            .on_new_window(|_, _| NewWindowResponse::Deny)
            .on_download(move |view, event| match event {
                DownloadEvent::Requested { url, destination } if export_url(&url, port) => {
                    let Ok(directory) = view.app_handle().path().download_dir() else {
                        return false;
                    };
                    let Ok(mut reserved) = destinations.lock() else {
                        return false;
                    };
                    let Ok(path) = reserved.destination(&directory, destination) else {
                        return false;
                    };
                    *destination = path;
                    true
                }
                DownloadEvent::Finished { .. } => true,
                _ => false,
            })
            .build()?;
        let handle = app.handle().clone();
        let monitor = std::thread::Builder::new()
            .name("native-profile-monitor".into())
            .spawn(move || {
                monitor_profile(
                    &stop_rx,
                    PROFILE_CHECK_INTERVAL,
                    &monitor_stopping,
                    || probe.verify().is_ok_and(|id| id == build_id),
                    || {
                        eprintln!(
                            "Native desktop detached: engine or profile is no longer compatible"
                        );
                        handle.exit(1);
                    },
                )
            })?;
        Ok(monitor)
    };
    let app = builder
        .setup(move |app| {
            // Tauri 2.12 превращает Err из setup в panic. Возвращаем ошибку
            // вызывающему коду после штатного выхода из цикла событий.
            let result =
                open(app).map_err(|e| io::Error::other(format!("Native window setup failed: {e}")));
            let failed = result.is_err();
            if monitor_tx.send(result).is_err() || failed {
                app.handle().exit(1);
            }
            Ok(())
        })
        .on_window_event(move |window, event| {
            // Закрытие единственного окна завершает attach, не скрывает его
            // в legacy tray и не управляет внешним engine.
            if window.label() == NATIVE_WINDOW
                && matches!(event, WindowEvent::Destroyed)
                && !window_stopping.swap(true, Ordering::AcqRel)
            {
                window.app_handle().exit(0);
            }
        })
        .build(context)?;
    let exit_code = app.run_return(move |_, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
            event_stopping.store(true, Ordering::Release);
            let _ = event_stop_tx.send(());
        }
    });
    stopping.store(true, Ordering::Release);
    let _ = stop_tx.send(());
    let monitor = monitor_rx
        .try_recv()
        .map_err(|_| io::Error::other("Native profile monitor unavailable"))??;
    let monitor_ok = monitor
        .join()
        .map_err(|_| io::Error::other("Native profile monitor failed"))?;
    if !monitor_ok || exit_code != 0 {
        return Err(
            std::io::Error::other("Native engine or profile is no longer compatible").into(),
        );
    }
    if let Ok((update, bytes)) = ready_rx.try_recv() {
        update.install(bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview_storage_follows_native_cache_and_durable_identity() {
        let root = tempfile::tempdir().unwrap();
        let defaults = DesktopDefaults::windows(root.path().join("local"));
        let cache = root.path().join("cache");
        let mut env = Environment::default();
        env.paths.cache = Some(cache.clone());
        env.profile = Some("testing".into());
        let id = "a".repeat(32);
        let dir = webview_directory(&defaults, &env, &id).unwrap();
        assert_eq!(
            dir,
            cache
                .join("activitywatch_native/profiles/testing/aw-tauri")
                .join(&id)
        );
        assert!(!dir.exists());
        assert_ne!(
            dir,
            webview_directory(&defaults, &env, &"b".repeat(32)).unwrap()
        );
        assert!(webview_directory(&defaults, &env, "../other").is_err());
        env.profile = Some("research".into());
        assert_ne!(dir, webview_directory(&defaults, &env, &id).unwrap());
    }

    #[test]
    fn shell_update_requires_the_fork_and_matching_windows_asset() {
        let asset = "https://github.com/MrVaylis/activitywatch/releases/download/v1.2.3/activitywatch-tauri-1.2.3-windows-x86_64.nsis.zip";
        assert!(shell_asset(&Url::parse(asset).unwrap(), "1.2.3"));
        assert!(!shell_asset(&Url::parse(asset).unwrap(), "1.2.4"));
        for other in [
            asset.replace("https:", "http:"),
            asset.replace("MrVaylis", "ActivityWatch"),
            asset.replace("tauri-", "tauri-research-"),
            asset.replace("x86_64", "aarch64"),
            asset.replace("nsis.zip", "json"),
        ] {
            assert!(!shell_asset(&Url::parse(&other).unwrap(), "1.2.3"));
        }
    }

    #[test]
    fn key_identity_ignores_minisign_comment_and_key_number() {
        let encoded = |id: u8| {
            let mut packet = b"Ed".to_vec();
            packet.extend([id; 8]);
            packet.extend([7; 32]);
            STANDARD.encode(format!(
                "untrusted comment: key {id}\n{}\n",
                STANDARD.encode(packet)
            ))
        };
        assert_eq!(minisign_key(&encoded(1)), Some([7; 32]));
        assert_eq!(minisign_key(&encoded(2)), minisign_key(&encoded(1)));
        assert_eq!(minisign_key(""), None);
    }

    #[test]
    fn dashboard_and_downloads_have_distinct_scopes() {
        let parse = |s| Url::parse(s).unwrap();
        assert!(dashboard_navigation(
            &parse("http://127.0.0.1:5600/query"),
            5600
        ));
        assert!(!dashboard_navigation(
            &parse("http://127.0.0.1:5600/api/v1/info"),
            5600
        ));
        assert!(export_url(&parse("blob:http://127.0.0.1:5600/id"), 5600));
        assert!(!export_url(&parse("blob:http://127.0.0.1:5601/id"), 5600));
        assert!(!export_url(&parse("http://127.0.0.1:5600/file"), 5600));
    }

    #[test]
    fn version_must_fit_the_webui_transport() {
        assert!(valid_version(&"a".repeat(96)));
        for bad in ["", "v1/2", "1.2.3 ", &"a".repeat(97)] {
            assert!(!valid_version(bad));
        }
    }

    #[test]
    fn attach_info_requires_exact_version_and_profile_and_capabilities() {
        let profile = "a".repeat(32);
        let mut info = AttachInfo {
            api_version: "v1".into(),
            mode: "durable".into(),
            product_version: "1.2.3-beta+build.9".into(),
            durable_writes: true,
            profile_id: Some(profile.clone()),
            embedded_webui: true,
            webui_build_id: "synthetic-ui".into(),
        };
        assert!(info.matches(&profile, "1.2.3-beta+build.9"));
        assert!(!info.matches(&profile, "1.2.3-beta+build.8"));
        assert!(!info.matches(&"b".repeat(32), "1.2.3-beta+build.9"));
        info.embedded_webui = false;
        assert!(!info.matches(&profile, "1.2.3-beta+build.9"));
        info.embedded_webui = true;
        info.durable_writes = false;
        assert!(!info.matches(&profile, "1.2.3-beta+build.9"));
        info.durable_writes = true;
        info.api_version = "v0".into();
        assert!(!info.matches(&profile, "1.2.3-beta+build.9"));
        info.api_version = "v1".into();
        info.mode = "read_only".into();
        assert!(!info.matches(&profile, "1.2.3-beta+build.9"));
    }

    #[test]
    fn attach_info_rejects_missing_machine_readable_version() {
        let missing_version = serde_json::json!({
            "api_version": "v1", "mode": "durable", "durable_writes": true,
            "profile_id": "a".repeat(32), "embedded_webui": true, "webui_build_id": "synthetic-ui",
            "server": {"version": "v1.2.3 (aw-engine)"}
        });
        assert!(serde_json::from_value::<AttachInfo>(missing_version).is_err());
    }

    #[test]
    fn monitor_stops_without_a_request_after_shutdown() {
        let (tx, rx) = mpsc::channel();
        tx.send(()).unwrap();
        let stopping = AtomicBool::new(false);
        assert!(monitor_profile(
            &rx,
            Duration::ZERO,
            &stopping,
            || panic!("shutdown must avoid a request"),
            || panic!("normal shutdown must not report incompatibility"),
        ));
    }

    #[test]
    fn monitor_fails_closed_on_first_incompatible_response() {
        let (_tx, rx) = mpsc::channel();
        let stopping = AtomicBool::new(false);
        let reported = AtomicBool::new(false);
        assert!(!monitor_profile(
            &rx,
            Duration::ZERO,
            &stopping,
            || false,
            || reported.store(true, Ordering::Release),
        ));
        assert!(reported.load(Ordering::Acquire));
        assert!(stopping.load(Ordering::Acquire));
    }

    #[test]
    fn navigation_stays_on_the_exact_loopback_origin() {
        assert!(same_origin(
            &Url::parse("http://127.0.0.1:5600/settings/notifications").unwrap(),
            5600
        ));
        for value in [
            "https://127.0.0.1:5600/",
            "http://localhost:5600/",
            "http://127.0.0.1:5601/",
            "http://127.0.0.1.example.org:5600/",
            "http://example.org@127.0.0.1:5600/",
        ] {
            assert!(!same_origin(&Url::parse(value).unwrap(), 5600), "{value}");
        }
    }
}
