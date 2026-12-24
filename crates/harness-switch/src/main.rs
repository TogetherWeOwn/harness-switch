#![deny(clippy::disallowed_methods)]

fn main() {
    let argv: Vec<_> = std::env::args_os().collect();
    std::process::exit(harness_switch::app::run(&argv));
}
