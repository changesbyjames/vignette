//! `vignette-native`: the native runtime's command line with the built-in plugins. See
//! [`vignette_native::cli`].

fn main() -> std::process::ExitCode {
    vignette_native::cli::main_with(Vec::new())
}
