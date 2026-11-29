use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=REWIND_FFMPEG_SDK");
    println!("cargo:rerun-if-changed=native/ffmpeg_capture.c");
    if let Some(sdk) = env::var_os("REWIND_FFMPEG_SDK") {
        build_ffmpeg(Path::new(&sdk)).expect("failed to build Rewind's FFmpeg libraries");
    }
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "dispatch",
            "browse_path",
            "tray_action",
            "control_action",
            "setup_confirm",
            "setup_install",
        ]),
    ))
    .expect("failed to build Rewind's Tauri configuration");
}

fn build_ffmpeg(sdk: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let sdk = std::path::absolute(sdk)?;
    for directory in ["include", "lib", "bin"] {
        let path = sdk.join(directory);
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("OUT_DIR was not set")?);
    let profile = out
        .ancestors()
        .nth(3)
        .ok_or("missing Cargo output directory")?;
    let runtime = profile.join("ffmpeg-native");
    fs::create_dir_all(&runtime)?;
    let compiler = cc::Build::new()
        .cargo_metadata(false)
        .static_crt(true)
        .try_get_compiler()?;
    if !compiler.is_like_msvc() {
        return Err("FFmpeg libraries require an MSVC toolchain".into());
    }
    let bridge = out.join("rewind-ffmpeg.dll");
    let status = compiler
        .to_command()
        .args(["/nologo", "/O2", "/LD", "/std:c17"])
        .arg(format!("/I{}", sdk.join("include").display()))
        .arg(format!("/Fo{}", out.join("ffmpeg_capture.obj").display()))
        .arg("native/ffmpeg_capture.c")
        .arg("/link")
        .arg(format!("/LIBPATH:{}", sdk.join("lib").display()))
        .arg(format!("/OUT:{}", bridge.display()))
        .arg(format!(
            "/IMPLIB:{}",
            out.join("rewind-ffmpeg.lib").display()
        ))
        .args([
            "avcodec.lib",
            "avdevice.lib",
            "avfilter.lib",
            "avformat.lib",
            "avutil.lib",
            "swscale.lib",
        ])
        .status()?;
    if !status.success() {
        return Err(format!("could not compile the FFmpeg bridge ({status})").into());
    }
    for entry in fs::read_dir(sdk.join("bin"))? {
        let entry = entry?;
        if entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
        {
            fs::copy(entry.path(), runtime.join(entry.file_name()))?;
        }
    }
    fs::copy(sdk.join("LICENSE"), runtime.join("FFmpeg-LICENSE.txt"))?;
    fs::copy(bridge, runtime.join("rewind-ffmpeg.dll"))?;
    Ok(())
}
