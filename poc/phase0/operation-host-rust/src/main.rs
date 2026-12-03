#[cfg(windows)]
mod host;
#[cfg(windows)]
mod job;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod shell;

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    host::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This experiment requires Windows named pipes and access tokens");
    std::process::exit(1);
}
