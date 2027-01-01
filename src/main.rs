/* std's eprintln! panics when stderr cannot be written, because its disk is full or its terminal or
pipe is gone, and one such panic ends the hub's once-a-second work while the hub still answers. A
test keeps std's, whose output the harness captures. It must stand above the modules to reach them */
#[cfg(not(test))]
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod backend;
mod bridge;
mod cli;
mod hub;
mod sys;
mod tui;
mod wire;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/* how long a test waits for what must happen: only a hang lasts this long, so the limit never
measures the machine. A slower way to the same result has to take longer than this, or it
stands in for the one under test */
#[cfg(test)]
const STUCK: std::time::Duration = std::time::Duration::from_secs(120);

#[tokio::main]
async fn main() {
    sys::keep_std_handles_private();
    sys::leave_starters_tree();
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("bridge")) {
        let mut parsed = Vec::<String>::new();
        let args = args.try_for_each(|arg| match arg.into_string() {
            Ok(arg) => {
                parsed.push(arg);
                Ok(())
            }
            Err(arg) => {
                let name = cli::native_arg_label(
                    &arg,
                    parsed.last().map(String::as_str),
                    "bridge argument",
                );
                Err(format!("{name} is not valid UTF-8"))
            }
        });
        let result = match args {
            Ok(()) => bridge::run(&parsed).await,
            Err(error) => Err(error.into()),
        };
        if let Err(error) = result {
            eprintln!("amesh: {error}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(code) = cli::run() {
        std::process::exit(code);
    }
    if let Err(error) = hub::serve().await {
        eprintln!("amesh: {error}");
        std::process::exit(1);
    }
}
