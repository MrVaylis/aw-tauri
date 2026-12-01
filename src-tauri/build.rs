fn main() {
    let webui_var = std::env::var("AW_WEBUI_DIR");
    if webui_var.is_err() {
        panic!("AW_WEBUI_DIR environment variable not set, Try running make");
    }

    // Пересборка при изменении каталога Web UI.
    println!("cargo:rerun-if-changed={}", webui_var.unwrap());
    println!("cargo:rerun-if-env-changed=AW_WEBUI_DIR");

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
        tauri_build::try_build(
            tauri_build::Attributes::new()
                .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest()),
        )
        .expect("failed to run Tauri build script");
    } else {
        tauri_build::build();
    }
}
