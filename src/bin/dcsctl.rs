//! dcsctl command-line binary: a thin wrapper around `dcsctl::cli::main`.

fn main() {
    std::process::exit(dcsctl::cli::main());
}
