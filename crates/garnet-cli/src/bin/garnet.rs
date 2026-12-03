// Compatibility entry point for installations and scripts using the old name.
#[path = "../entrypoint.rs"]
mod entrypoint;

fn main() -> std::process::ExitCode {
    entrypoint::run()
}
