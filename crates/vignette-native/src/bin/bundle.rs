//! `vignette-native-bundle [executable]`: assembles `<executable>.app` beside this executable, from
//! the executable (default `vignette-native`; a build with plugins linked in has its own name),
//! the `vignette-native-helper` built with it, and CEF's framework, so Chromium can run. Build them
//! first (`cargo build -p vignette-native --bins`).

use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(std::path::Path::to_path_buf)) else {
        eprintln!("cannot find this executable's directory");
        return ExitCode::FAILURE;
    };
    let name = std::env::args().nth(1).unwrap_or_else(|| "vignette-native".into());
    let info = cef::build_util::mac::BundleInfo::new(
        &name,
        &format!("io.github.changesbyjames.{name}"),
        "Vignette Native",
        "English",
        semver::Version::new(0, 1, 0),
    );
    match cef::build_util::mac::bundle(&dir, &dir, &name, "vignette-native-helper", None, info) {
        Ok(app) => {
            // A background app: no Dock icon, no menu bar, until the preview opens a window.
            let plist = app.join("Contents/Info.plist");
            let _ = std::process::Command::new("plutil")
                .args(["-replace", "LSUIElement", "-bool", "true"])
                .arg(&plist)
                .status();
            println!("{}", app.join("Contents/MacOS").join(&name).display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
