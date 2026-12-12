//! The CEF subprocess executable: renderer, GPU and utility processes. The bundle copies it into
//! `vignette-native Helper*.app`, beside CEF's framework.
#![allow(unsafe_code)]

fn main() {
    let args = cef::args::Args::new();
    #[cfg(target_os = "macos")]
    let _loader = {
        let exe = std::env::current_exe().expect("the helper's path");
        let loader = cef::library_loader::LibraryLoader::new(&exe, true);
        assert!(loader.load(), "load the Chromium Embedded Framework");
        loader
    };
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let code = cef::execute_process(Some(args.as_main_args()), None::<&mut cef::App>, std::ptr::null_mut());
    std::process::exit(code.max(0));
}
