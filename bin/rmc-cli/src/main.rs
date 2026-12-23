//! Binary entry point for `rmc`.

use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(rmc_cli::run(env::args_os()).code())
}
