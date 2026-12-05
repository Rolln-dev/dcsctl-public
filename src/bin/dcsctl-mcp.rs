//! dcsctl-mcp binary: a thin wrapper around `dcsctl::mcp::main`.
//!
//! `record start` re-launches the current executable as `record-worker`, so
//! that hidden subcommand is routed to the CLI entry point here too.

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("record-worker")) {
        std::process::exit(dcsctl::cli::main());
    }
    std::process::exit(dcsctl::mcp::main());
}
