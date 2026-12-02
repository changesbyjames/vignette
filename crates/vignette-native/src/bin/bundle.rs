//! `vignette-native-bundle`: assembles `vignette-native.app` beside this executable, from the
//! `vignette-native` and `vignette-native-helper` built with it and CEF's framework, so Chromium
//! can run. Build all three first (`cargo build -p vignette-native --bins`).

use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(std::path::Path::to_path_buf)) else {
        eprintln!("cannot find this executable's directory");
        return ExitCode::FAILURE;
    };
    let info = cef::build_util::mac::BundleInfo::new(
        "vignette-native",
        "io.github.changesbyjames.vignette-native",
        "Vignette Native",
        "English",
        semver::Version::new(0, 1, 0),
    );
    match cef::build_util::mac::bundle(&dir, &dir, "vignette-native", "vignette-native-helper", None, info) {
        Ok(app) => {
            // A background app: no Dock icon, no menu bar, until the preview opens a window.
            let plist = app.join("Contents/Info.plist");
            let _ = std::process::Command::new("plutil")
                .args(["-replace", "LSUIElement", "-bool", "true"])
                .arg(&plist)
                .status();
            println!("{}", app.join("Contents/MacOS/vignette-native").display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
