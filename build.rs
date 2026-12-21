use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Element IDs/debug info are needed by the embedded MCP server
    // (get_element_tree, find_elements_by_id, @testable properties).
    // Gated by SLINT_EMIT_DEBUG_INFO so normal release builds stay lean.
    let debug = std::env::var_os("SLINT_EMIT_DEBUG_INFO").is_some();
    // Cupertino matches the Mac-inspired look (overlay scrollbar, Apple-style
    // controls) better than the default Fluent style.
    let config = slint_build::CompilerConfiguration::new()
        .with_debug_info(debug)
        .with_style("cupertino".to_string());
    slint_build::compile_with_config("ui/main.slint", config).unwrap();

    embed_windows_icon();
}

/// Embeds `assets/stocks.ico` into the executable's Windows resources so
/// Explorer, the taskbar and Alt-Tab show the Stocks icon. Uses only tools
/// already present on the machine (rc.exe from the Windows SDK, or windres
/// for GNU targets) - no extra crate. Skips silently when no resource
/// compiler is available, so the build never fails over an icon.
fn embed_windows_icon() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets = manifest.join("assets");
    let rc_file = assets.join("icon.rc");
    let ico_file = assets.join("stocks.ico");
    if !rc_file.is_file() || !ico_file.is_file() {
        return;
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/stocks.ico");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let is_msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");

    if is_msvc {
        if let Some(rc) = find_rc() {
            let res = out_dir.join("stocks-icon.res");
            let status = Command::new(rc)
                .current_dir(&assets)
                .args(["/nologo", "/fo", &res.to_string_lossy(), "icon.rc"])
                .status();
            match status {
                Ok(s) if s.success() => {
                    println!("cargo:rustc-link-arg-bins={}", res.display());
                }
                other => println!(
                    "cargo:warning=stocks icon: rc.exe could not compile assets/icon.rc ({other:?}); exe icon skipped"
                ),
            }
        }
    } else if let Some(windres) = find_on_path("windres.exe") {
        let obj = out_dir.join("stocks-icon.o");
        let status = Command::new(windres)
            .current_dir(&assets)
            .args(["-i", "icon.rc", "-O", "coff", "-o", &obj.to_string_lossy()])
            .status();
        match status {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg-bins={}", obj.display());
            }
            other => println!(
                "cargo:warning=stocks icon: windres could not compile assets/icon.rc ({other:?}); exe icon skipped"
            ),
        }
    }
}

/// Locates rc.exe: PATH first, then the Windows SDK's versioned bin folders
/// (`Windows Kits\10\bin\<version>\x64\rc.exe`, newest version wins).
fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = find_on_path("rc.exe") {
        return Some(rc);
    }
    let mut roots = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(pf) = std::env::var_os(var) {
            roots.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
        }
    }
    let mut candidates: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let version: Vec<u32> = name.split('.').filter_map(|p| p.parse().ok()).collect();
            if version.is_empty() {
                continue;
            }
            let rc = entry.path().join("x64").join("rc.exe");
            if rc.is_file() {
                candidates.push((version, rc));
            }
        }
    }
    candidates.sort();
    candidates.pop().map(|(_, rc)| rc)
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(exe)).find(|p| p.is_file())
}
