#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(freefall_client_core::runner::main_with(freefall_linux::CLIENT_NAME, freefall_linux::real_setup));
}

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(freefall_client_core::runner::main(freefall_linux::CLIENT_NAME, freefall_linux::real_backends));
}
