//! hecate-greetd: a greetd greeter that is hecate's own lock screen.

mod access;
mod export;
mod greetd;
mod greeter;
mod link;
mod login;
mod outputs;
mod sessions;
mod sys;

use std::process::ExitCode;

/// A line on stderr and in the journal (`journalctl -t hecate-greetd`).
pub fn log(msg: impl AsRef<str>) {
    eprintln!("hecate-greetd: {}", msg.as_ref());
    sys::journal(msg.as_ref());
}

const USAGE: &str = "\
hecate-greetd: greetd greeter for hecate, the haiiro login screen (hecate-shell greeter)

Usage:
  hecate-greetd session [-- <hecate args>]   greetd's default_session command (as the greeter)
  hecate-greetd ui                           the login screen, autostarted by the greeter's hecate
  hecate-greetd sync [--json]                share your keyboard, displays, name and avatar with the login screen (your shell runs it)
  hecate-greetd preview                      show the login screen in your session
  hecate-greetd users | sessions             print who and what the login screen offers, as JSON
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("session") => {
            let rest = match args.iter().position(|a| a == "--") {
                Some(i) => args[i + 1..].to_vec(),
                None => Vec::new(),
            };
            greeter::session(&rest)
        }
        Some("ui") => greeter::ui(),
        Some("sync") => export::sync().map(|status| {
            if args.iter().any(|a| a == "--json") {
                println!("{status}");
            } else if status["shared"] == true {
                println!(
                    "synced {} for the login screen: keyboard {}, displays {}, display profiles {}, avatar {}",
                    status["user"].as_str().unwrap_or("?"),
                    status["keyboard"],
                    status["outputs"],
                    status["profiles"],
                    if status["avatar"] == true {
                        "yes"
                    } else {
                        "no"
                    }
                );
            } else {
                println!("not shared (greeter.share is off in the shell config); export cleared");
            }
        }),
        Some("preview") => greeter::preview(),
        Some("users") => serde_json::to_string_pretty(&sessions::users())
            .map(|s| println!("{s}"))
            .map_err(std::io::Error::other),
        Some("sessions") => serde_json::to_string_pretty(&sessions::sessions())
            .map(|s| println!("{s}"))
            .map_err(std::io::Error::other),
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some("-V" | "--version") => {
            println!("hecate-greetd {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hecate-greetd: {e}");
            ExitCode::FAILURE
        }
    }
}
