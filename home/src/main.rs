//! `vulpine-home <command> [args…]`: Home Assistant from the command line. See the crate docs in lib.rs.

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    std::process::exit(vulpine_home::run_main(&args));
}
