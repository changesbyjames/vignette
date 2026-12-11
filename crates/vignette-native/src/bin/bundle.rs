//! `vignette-native-bundle [--out DIR] [EXECUTABLE...]`: lays out a runnable runtime from
//! executables built beside this one (default `vignette-native`; a build with plugins linked in
//! has its own name, such as `vignette-native-moq`), the `vignette-native-helper` built with them,
//! and CEF's files, so Chromium can run. Build them first (`cargo build -p vignette-native --bins`).
//!
//! - macOS: `DIR/<first executable>.app`, with CEF's framework and the helper apps; the other
//!   executables sit beside the first in `Contents/MacOS`. `DIR` defaults to this executable's
//!   directory.
//! - Windows and Linux: `DIR` holds the executables, the helper, `libcef` and its resources, as
//!   CEF expects them beside the executable (and, on Windows, each executable's manifest). `DIR`
//!   defaults to `bundle` in this executable's directory.
//!
//! It prints the path of each runnable executable. FFmpeg's libraries are not copied: the
//! distribution build (`scripts/native-dist.mjs`) adds them.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

/// Lay out a runnable vignette-native, with Chromium.
#[derive(Parser, Debug)]
#[command(name = "vignette-native-bundle", version)]
struct Args {
    /// Where to lay it out.
    #[arg(long)]
    out: Option<PathBuf>,
    /// The executables, built beside this one; the first names a macOS app bundle.
    #[arg(default_value = "vignette-native")]
    executables: Vec<String>,
}

/// CEF's subprocess executable, built beside the runtime.
const HELPER: &str = "vignette-native-helper";

fn main() -> ExitCode {
    let args = Args::parse();
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) else {
        eprintln!("cannot find this executable's directory");
        return ExitCode::FAILURE;
    };
    match bundle(&dir, args.out, &args.executables) {
        Ok(executables) => {
            for executable in executables {
                println!("{}", executable.display());
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn bundle(dir: &Path, out: Option<PathBuf>, executables: &[String]) -> Result<Vec<PathBuf>, String> {
    let out = out.unwrap_or_else(|| dir.to_path_buf());
    std::fs::create_dir_all(&out).map_err(|error| format!("{}: {error}", out.display()))?;
    let (name, others) = executables.split_first().ok_or("no executable to bundle")?;
    let version = semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(|error| error.to_string())?;
    let info = cef::build_util::mac::BundleInfo::new(
        name,
        &format!("io.github.changesbyjames.{name}"),
        "Vignette Native",
        "English",
        version,
    );
    let app = cef::build_util::mac::bundle(&out, dir, name, HELPER, None, info).map_err(|error| error.to_string())?;
    // A background app: no Dock icon, no menu bar, until the preview opens a window.
    let plist = app.join("Contents/Info.plist");
    let status = std::process::Command::new("plutil")
        .args(["-replace", "LSUIElement", "-bool", "true"])
        .arg(&plist)
        .status()
        .map_err(|error| format!("plutil: {error}"))?;
    if !status.success() {
        return Err(format!("plutil could not edit {}", plist.display()));
    }
    let macos = app.join("Contents/MacOS");
    let mut runnable = vec![macos.join(name)];
    for other in others {
        let to = macos.join(other);
        copy_executable(&dir.join(other), &to)?;
        runnable.push(to);
    }
    Ok(runnable)
}

#[cfg(not(target_os = "macos"))]
fn bundle(dir: &Path, out: Option<PathBuf>, executables: &[String]) -> Result<Vec<PathBuf>, String> {
    let out = out.unwrap_or_else(|| dir.join("bundle"));
    let cef = cef::sys::get_cef_dir().ok_or("CEF's files were not found; build with the `web` feature first")?;
    copy_files(&cef, &out)?;
    copy_files(&cef.join("locales"), &out.join("locales"))?;
    if executables.is_empty() {
        return Err("no executable to bundle".into());
    }
    let mut runnable = Vec::new();
    for name in executables.iter().map(String::as_str).chain([HELPER]) {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let to = out.join(&file);
        copy_executable(&dir.join(&file), &to)?;
        // Chromium reads the Windows version through the manifest's supported OS list.
        #[cfg(target_os = "windows")]
        std::fs::write(out.join(format!("{file}.manifest")), include_bytes!("windows.manifest"))
            .map_err(|error| format!("{file}.manifest: {error}"))?;
        if name != HELPER {
            runnable.push(to);
        }
    }
    Ok(runnable)
}

/// Copies CEF's runtime files from `from` (not its directories, nor what only building needs).
#[cfg(not(target_os = "macos"))]
fn copy_files(from: &Path, to: &Path) -> Result<(), String> {
    /// Files CEF's distribution holds for building or for its sandbox, which the runtime does not
    /// use (it runs without the sandbox).
    fn needed(name: &str) -> bool {
        let skipped_extensions = [".lib", ".a", ".txt", ".json", ".html", ".cmake"];
        let skipped = ["CMakeLists.txt", "archive.json", "chrome-sandbox", "bootstrap.exe", "bootstrapc.exe"];
        // `vk_swiftshader_icd.json` is SwiftShader's Vulkan driver manifest, which Chromium needs.
        name == "vk_swiftshader_icd.json"
            || !(skipped.contains(&name) || skipped_extensions.iter().any(|extension| name.ends_with(extension)))
    }
    std::fs::create_dir_all(to).map_err(|error| format!("{}: {error}", to.display()))?;
    let entries = std::fs::read_dir(from).map_err(|error| format!("{}: {error}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let is_file = entry.file_type().map_err(|error| error.to_string())?.is_file();
        if is_file && needed(&name.to_string_lossy()) {
            std::fs::copy(entry.path(), to.join(&name))
                .map_err(|error| format!("{}: {error}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn copy_executable(from: &Path, to: &Path) -> Result<(), String> {
    if !from.is_file() {
        return Err(format!("{} is missing; build it first", from.display()));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    std::fs::copy(from, to).map_err(|error| format!("{}: {error}", from.display()))?;
    Ok(())
}
