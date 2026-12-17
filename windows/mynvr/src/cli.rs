//! The command line of MyNVR.exe and MyNVRConsole.exe.
//!
//! MyNVRConsole.exe              start MyNVR, go2rtc and the gateway
//! MyNVR.exe                     the same in the background, with an icon
//!                               next to the clock
//! MyNVRConsole.exe stop         stop a running MyNVR
//! MyNVRConsole.exe gateway      run only the gateway

use std::io::{self, BufRead};

const USAGE: &str = "\
Runs MyNVR on Windows.

Usage: MyNVRConsole.exe [command]

Commands:
  run              start MyNVR, go2rtc and the gateway (default)
  tray             start MyNVR in the background, with an icon next to the clock
  stop [--wait S]  stop a running MyNVR, waiting up to S seconds (default 180)
  gateway          run only the gateway
  go2rtc-config    write the go2rtc config file
";

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn go2rtc_config() -> i32 {
    let p = crate::paths::paths();

    match std::process::Command::new(&p.python)
        .args(["-m", "frigate_win.go2rtc_config"])
        .current_dir(&p.install_dir)
        .env("PYTHONPATH", format!("{0};{0}/windows", p.install_dir))
        .env("FRIGATE_INSTALL_DIR", &p.install_dir)
        .status()
    {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("Unable to run {}: {e}", p.python);
            1
        }
    }
}

/// Run a command. Without a console, as MyNVR.exe, no arguments start the
/// icon next to the clock.
pub fn main(windowless: bool) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);

    let code = match command {
        None if windowless => crate::tray::main(),
        None => crate::launcher::console_main(),
        Some("run") => {
            if has_flag(&args, "--stop-on-stdin-eof") {
                crate::launcher::main(true)
            } else {
                crate::launcher::console_main()
            }
        }
        Some("tray") => crate::tray::main(),
        Some("stop") => {
            let wait = args
                .iter()
                .position(|a| a == "--wait")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| s.parse().ok())
                .unwrap_or(180);
            crate::launcher::stop_main(wait)
        }
        Some("gateway") => crate::gateway::main(has_flag(&args, "--stop-on-stdin-eof")),
        Some("go2rtc-config") => go2rtc_config(),
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            0
        }
        Some(other) => {
            eprintln!("Unknown command {other}\n\n{USAGE}");
            2
        }
    };

    if code != 0 && !windowless && crate::win::console_opened_for_this() {
        // the console closes when MyNVRConsole.exe exits, keep the messages
        // readable
        eprintln!("\nPress Enter to close this window.");
        let _ = io::stdin().lock().read_line(&mut String::new());
    }

    code
}
