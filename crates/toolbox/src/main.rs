//! `milyan-toolbox`: the daemon that runs inside a session sandbox.
//!
//! `milyan-toolbox serve` answers requests from stdin on stdout until stdin
//! ends. With any other arguments it prints its version.

use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("serve") {
        return match milyan_toolbox::serve(io::stdin().lock(), io::stdout()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("milyan-toolbox: {error}");
                ExitCode::FAILURE
            }
        };
    }
    println!(
        "milyan-toolbox {} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        milyan_toolbox_protocol::PROTOCOL_VERSION
    );
    ExitCode::SUCCESS
}
