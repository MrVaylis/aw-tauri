fn main() {
    let mut attributes = tauri_build::Attributes::new();
    if cfg!(feature = "native-only") {
        // WebUI отдаёт внешний Engine. Окну не нужны разрешения legacy IPC.
        attributes = attributes
            .capabilities_path_pattern("./native/capabilities/*.json")
            .app_manifest(
                tauri_build::AppManifest::new()
                    .permissions_path_pattern("./native/permissions/*.toml"),
            );
    } else {
        let webui = std::env::var("AW_WEBUI_DIR")
            .expect("AW_WEBUI_DIR environment variable not set, Try running make");
        println!("cargo:rerun-if-changed={webui}");
        println!("cargo:rerun-if-env-changed=AW_WEBUI_DIR");
    }

    // Tauri привязывает ресурсы Windows только к бинарным целям. Тестовый
    // EXE библиотеки тоже импортирует TaskDialogIndirect (через rfd), поэтому
    // Common Controls v6 должны быть активированы до запуска процесса.
    //
    // Для MSVC встраиваем зависимость через линкер во все цели пакета,
    // включая unit-тесты. Остальные ресурсы Tauri сохраняем, а её отдельный
    // манифест отключаем, чтобы не создавать два RT_MANIFEST в EXE приложения.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
        attributes = attributes
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
    }
    tauri_build::try_build(attributes).expect("failed to run Tauri build script");
}
