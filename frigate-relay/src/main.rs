//! `vulpine-frigate-relay <command> [args…]`: Frigate's review alerts, signed, to the gateway's webhook intake. See the crate docs in lib.rs.

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    std::process::exit(vulpine_frigate_relay::run_main(&args));
}
