use std::path::PathBuf;

fn find_webview2_dll(profile: &std::path::Path) -> Option<PathBuf> {
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").ok()?.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => return None,
    };
    std::fs::read_dir(profile.join("build"))
        .ok()?
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("webview2-com-sys-")
        })
        .map(|e| e.path().join("out").join(arch).join("WebView2Loader.dll"))
        .filter(|p| p.is_file())
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    println!("cargo:rerun-if-changed=tauri.conf.json");

    if let Ok(out_dir) = std::env::var("OUT_DIR") {
        let out_path = PathBuf::from(&out_dir);
        let dest = out_path.join("WebView2Loader.dll");
        let mut copied = false;
        if let Some(target_profile_dir) = out_path.ancestors().nth(3) {
            if let Some(dll) = find_webview2_dll(target_profile_dir) {
                if std::fs::copy(&dll, &dest).is_ok() {
                    copied = true;
                }
                let profile_dest = target_profile_dir.join("WebView2Loader.dll");
                let _ = std::fs::copy(&dll, &profile_dest);
            }
        }
        if !copied {
            let _ = std::fs::write(&dest, b"");
        }
    }

    tauri_build::build();
    // tauri-build only passes its resource object to binary targets.
    if std::env::var("TARGET").is_ok_and(|t| t.ends_with("windows-gnu")) {
        println!(
            "cargo:rustc-link-search=native={}",
            std::env::var("OUT_DIR").unwrap()
        );
    }
}
