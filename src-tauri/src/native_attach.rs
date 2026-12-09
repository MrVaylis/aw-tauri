//! Отдельный desktop shell для явно выбранного engine без запуска legacy writer.

use aw_client_rust::native::NativeClient;
use tauri::{webview::WebviewWindowBuilder, Url, WebviewUrl};

fn same_origin(url: &Url, port: u16) -> bool {
    url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.port_or_known_default() == Some(port)
        && url.username().is_empty()
        && url.password().is_none()
}

pub fn run_native_attach(port: u16, profile_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let client = NativeClient::for_profile(port, profile_id)?;
    client.verify_embedded_webui()?;
    let url = Url::parse(&format!("http://127.0.0.1:{port}/"))?;
    let script = format!("Object.defineProperty(globalThis, '__AW_NATIVE_PROFILE_ID', {{ value: '{profile_id}', writable: false, configurable: false }});");
    // Уникальная метка не входит в capabilities legacy main/module-alert.
    // Shell не регистрирует legacy IPC, updater, autostart или manager.
    tauri::Builder::default()
        .setup(move |app| {
            WebviewWindowBuilder::new(app, "native-dashboard", WebviewUrl::External(url.clone()))
                .title("ActivityWatch — native profile")
                .inner_size(1000.0, 720.0)
                .initialization_script(&script)
                .on_navigation(move |target| same_origin(target, port))
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
