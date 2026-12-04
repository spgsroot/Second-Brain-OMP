use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.first().is_some_and(|arg| arg == "brain") {
        match args.get(1).map(String::as_str) {
            Some("init" | "config" | "config-path") => {
                brain_kb_worker::host::run_cli(&args[1..]).map(|()| 0)
            }
            _ => brain_kb_worker::runtime::run_cli(&args[1..]).map(|()| 0),
        }
    } else {
        brain_kb_worker::cli::run(&args)
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
