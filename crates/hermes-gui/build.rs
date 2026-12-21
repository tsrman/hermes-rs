use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ICON_REL_PATH: &str = "../../assets/hsr-gui.ico";
const FILE_DESCRIPTION: &str = "Hermes Agent Desktop GUI";
const ORIGINAL_FILENAME: &str = "hsr-gui.exe";
const INTERNAL_NAME: &str = "hsr-gui";
const PRODUCT_NAME: &str = "Hermes Agent";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON_REL_PATH}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon_src = manifest_dir.join(ICON_REL_PATH);
    if !icon_src.is_file() {
        panic!("Missing Windows icon file: {}", icon_src.display());
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let icon_dst = out_dir.join("app.ico");
    fs::copy(&icon_src, &icon_dst).expect("copy app.ico into OUT_DIR");

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());
    let (major, minor, patch) = parse_semver_triplet(&version);
    let rc_content = format!(
        r#"1 ICON "app.ico"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "{FILE_DESCRIPTION}"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "{INTERNAL_NAME}"
            VALUE "OriginalFilename", "{ORIGINAL_FILENAME}"
            VALUE "ProductName", "{PRODUCT_NAME}"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    let rc_path = out_dir.join("app.rc");
    fs::write(&rc_path, rc_content).expect("write app.rc");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        let Some(rc_exe) = find_windows_rc_exe() else {
            println!("cargo:warning=rc.exe not found; skipping Windows icon embedding for {ORIGINAL_FILENAME}");
            return;
        };
        let status = Command::new(&rc_exe)
            .current_dir(&out_dir)
            .args(["/nologo", "/fo", "app.res", "app.rc"])
            .status()
            .unwrap_or_else(|e| panic!("failed to run {}: {e}", rc_exe.display()));
        if !status.success() {
            panic!("{} failed with status {status}", rc_exe.display());
        }
        let res_path = out_dir.join("app.res");
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    } else if target_env == "gnu" {
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let candidates = match arch.as_str() {
            "x86_64" => ["x86_64-w64-mingw32-windres", "windres"],
            "aarch64" => ["aarch64-w64-mingw32-windres", "windres"],
            _ => ["windres", "windres"],
        };
        let Some(windres) = candidates
            .into_iter()
            .find(|bin| Command::new(bin).arg("--version").output().is_ok())
        else {
            println!("cargo:warning=windres not found; skipping Windows icon embedding for {ORIGINAL_FILENAME}");
            return;
        };
        let status = Command::new(windres)
            .current_dir(&out_dir)
            .args(["-i", "app.rc", "-O", "coff", "-o", "app.res"])
            .status()
            .unwrap_or_else(|e| panic!("failed to run {windres}: {e}"));
        if !status.success() {
            panic!("{windres} failed with status {status}");
        }
        let res_path = out_dir.join("app.res");
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn parse_semver_triplet(ver: &str) -> (u16, u16, u16) {
    let mut parts = ver
        .split(['.', '-', '+'])
        .filter_map(|p| p.parse::<u16>().ok());
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn find_windows_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let arch_dir = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let host_arch_dirs = [arch_dir, "x64", "x86"];
    let kit_roots = [
        env::var_os("WindowsSdkDir").map(PathBuf::from),
        Some(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10")),
        Some(PathBuf::from(r"C:\Program Files\Windows Kits\10")),
    ];
    for root in kit_roots.into_iter().flatten() {
        let bin_dir = root.join("bin");
        let Ok(entries) = fs::read_dir(&bin_dir) else {
            continue;
        };
        let mut versions: Vec<(Vec<u32>, PathBuf)> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .map(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                let nums: Vec<u32> = name.split('.').filter_map(|s| s.parse().ok()).collect();
                (nums, p)
            })
            .filter(|(nums, _)| !nums.is_empty())
            .collect();
        versions.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, ver_dir) in versions {
            for host in host_arch_dirs {
                let candidate = ver_dir.join(host).join("rc.exe");
                if Path::new(&candidate).is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}
