//! Command-line entry point; all logic lives in the library.

use std::process::ExitCode;

fn main() -> ExitCode {
    dev_cache::run_main()
}
