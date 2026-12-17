//! MyNVR.exe: MyNVR in the background, with an icon next to the clock.

#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(mynvr::cli::main(true));
}
