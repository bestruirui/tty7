use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=patches/static.patch");
    println!("cargo:rerun-if-changed=patches/wuffs.patch");
    println!("cargo:rerun-if-env-changed=ZIG");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let manifest = include_str!("Cargo.toml").parse::<toml_edit::DocumentMut>()?;
    let metadata = &manifest["package"]["metadata"]["ghostty"];
    let version = metadata["version"].as_str().unwrap();
    let source = out.join(format!("ghostty-vt-{version}"));
    if !source.exists() {
        let archive = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()?
            .get(format!(
                "https://codeload.github.com/ghostty-org/ghostty/tar.gz/refs/tags/vt-{version}"
            ))
            .send()?
            .error_for_status()?
            .bytes()?;
        if Sha256::digest(&archive)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            != metadata["sha256"].as_str().unwrap()
        {
            return Err("Ghostty source checksum does not match libghostty-vt 1.0.2".into());
        }
        let staging = out.join("ghostty-download");
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        tar::Archive::new(GzDecoder::new(archive.as_ref())).unpack(&staging)?;
        fs::rename(staging.join(format!("ghostty-vt-{version}")), &source)?;
        fs::remove_dir(staging)?;
    }

    apply_patch(&source, include_str!("patches/static.patch"))?;

    let arch = env::var("CARGO_CFG_TARGET_ARCH")?;
    let os = env::var("CARGO_CFG_TARGET_OS")?;
    let abi = env::var("CARGO_CFG_TARGET_ENV")?;
    let target = match os.as_str() {
        "windows" | "linux" => format!("{arch}-{os}-{abi}"),
        "macos" => format!("{arch}-macos"),
        _ => {
            return Err(
                format!("unsupported Ghostty native target: {}", env::var("TARGET")?).into(),
            );
        }
    };
    let mut build = Command::new(env::var_os("ZIG").unwrap_or_else(|| "zig".into()));
    if os == "windows" && env::var("HOST")? == env::var("TARGET")? {
        println!("cargo:rerun-if-env-changed=INCLUDE");
        println!("cargo:rerun-if-env-changed=LIB");
        if let (Ok(include), Ok(libs)) = (env::var("INCLUDE"), env::var("LIB")) {
            // 便携式 MSVC 没有安装注册信息，按其标准编译环境向 Zig 提供 libc 路径。
            let mut libc = String::new();
            for (key, name, paths) in [
                ("include_dir", "stdlib.h", include.as_str()),
                ("sys_include_dir", "vcruntime.h", include.as_str()),
                ("crt_dir", "ucrt.lib", libs.as_str()),
                ("msvc_lib_dir", "vcruntime.lib", libs.as_str()),
                ("kernel32_lib_dir", "kernel32.lib", libs.as_str()),
            ] {
                let path = paths
                    .split(';')
                    .find(|path| PathBuf::from(path).join(name).is_file())
                    .ok_or_else(|| format!("MSVC environment does not contain {name}"))?;
                libc.push_str(&format!("{key}={path}\n"));
            }
            libc.push_str("cc_dir=\ndarwin_sdk_dir=\n");
            let path = out.join("libc.txt");
            fs::write(&path, libc)?;
            build.env("ZIG_LIBC", path);
            // 上游独立 translate-c 尚未读取 ZIG_LIBC，向其显式传递同一配置。
            apply_patch(&source, include_str!("patches/wuffs.patch"))?;
        }
    }
    let status = build
        .current_dir(&source)
        .args([
            "build",
            "-Demit-lib-vt",
            "-Demit-xcframework=false",
            "-Doptimize=ReleaseFast",
            "-Dcpu=baseline",
        ])
        .arg(format!("-Dtarget={target}"))
        .arg(format!(
            "-Dversion-string={}",
            metadata["app-version"].as_str().unwrap()
        ))
        .arg(format!("-Dlib-version-string={version}"))
        .arg("--prefix")
        .arg(out.join("zig-out"))
        .status()?;
    if !status.success() {
        return Err(format!("libghostty-vt build failed: {status}").into());
    }

    let lib = out.join("lib");
    fs::create_dir_all(&lib)?;
    let name = if os == "windows" {
        "ghostty-vt-static.lib"
    } else {
        "libghostty-vt.a"
    };
    fs::copy(out.join("zig-out/lib").join(name), lib.join(name))?;
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!(
        "cargo:rustc-link-lib=static={}",
        if os == "windows" {
            "ghostty-vt-static"
        } else {
            "ghostty-vt"
        }
    );
    if os == "windows" {
        println!("cargo:rustc-link-lib=ntdll");
        println!("cargo:rustc-link-lib=kernel32");
    }

    let include = source.join("include");
    let mut bindings = bindgen::Builder::default()
        .header(include.join("ghostty/vt.h").to_string_lossy())
        .clang_arg(format!("-I{}", include.display()))
        .clang_arg("-DGHOSTTY_STATIC")
        .clang_arg(format!("--target={}", env::var("TARGET")?));
    if os == "macos" {
        let sdk = Command::new("xcrun").arg("--show-sdk-path").output()?;
        if !sdk.status.success() {
            return Err("could not locate the macOS SDK for Ghostty bindings".into());
        }
        bindings = bindings.clang_arg(format!(
            "-isysroot{}",
            String::from_utf8(sdk.stdout)?.trim()
        ));
    }
    bindings
        .allowlist_function("ghostty_.*")
        .allowlist_type("Ghostty.*")
        .allowlist_var("GHOSTTY_.*")
        .prepend_enum_name(false)
        .derive_default(true)
        .derive_partialeq(true)
        .no_partialeq("GhosttyAllocatorVtable|GhosttyReader|GhosttyWriter|GhosttyMimeReader|GhosttyClipboardWrite|GhosttyClipboardRead")
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()?
        .write_to_file(out.join("bindings.rs"))?;
    Ok(())
}

// 单文件、单区块补丁严格匹配指定行，重复构建时跳过已应用的内容。
fn apply_patch(source: &Path, patch: &str) -> Result<(), Box<dyn Error>> {
    let mut lines = patch.lines();
    let name = lines.next().unwrap().strip_prefix("--- a/").unwrap();
    let header = lines.nth(1).unwrap();
    let (start, _) = header
        .strip_prefix("@@ -")
        .unwrap()
        .split_once(',')
        .unwrap();
    let start = start.parse::<usize>()? - 1;
    let mut before = Vec::new();
    let mut after = Vec::new();
    for line in lines {
        match line.as_bytes().first() {
            Some(b' ') => {
                before.push(&line[1..]);
                after.push(&line[1..]);
            }
            Some(b'-') => before.push(&line[1..]),
            Some(b'+') => after.push(&line[1..]),
            _ => return Err(format!("invalid Ghostty patch line: {name}").into()),
        }
    }
    let path = source.join(name);
    let original = fs::read_to_string(&path)?;
    let mut contents: Vec<_> = original.lines().collect();
    if contents.get(start..start + after.len()) == Some(after.as_slice()) {
        return Ok(());
    }
    if contents.get(start..start + before.len()) != Some(before.as_slice()) {
        return Err(format!("Ghostty patch does not match {name}:{}", start + 1).into());
    }
    contents.splice(start..start + before.len(), after);
    fs::write(path, format!("{}\n", contents.join("\n")))?;
    Ok(())
}
