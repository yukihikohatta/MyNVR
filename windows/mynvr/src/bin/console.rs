//! MyNVRConsole.exe: MyNVR in a console, and its commands.

fn main() {
    std::process::exit(mynvr::cli::main(false));
}
