fn main() {
    let argv: Vec<_> = std::env::args_os().collect();
    std::process::exit(harness_switch::app::run(&argv));
}
