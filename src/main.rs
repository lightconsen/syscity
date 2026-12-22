//! Syscity - Main entry point
//!
//! This is the main entry point for the Syscity application.
//! It initializes the application and runs the CLI.

use clap::Parser;
use syscity::cli::Cli;

fn main() {
    // `Cli::execute` is one large async state machine covering every
    // subcommand. In debug builds on Windows its future does not fit in the
    // 1 MiB default main-thread stack, so run the async entry point on a
    // thread with a normal desktop stack instead.
    let handle = match std::thread::Builder::new()
        .name("syscity-main".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(async_main)
    {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("Failed to start main thread: {err}");
            std::process::exit(1);
        }
    };
    if let Err(payload) = handle.join() {
        std::panic::resume_unwind(payload);
    }
}

#[tokio::main]
async fn async_main() {
    // Parsed before initializing because `--profile` decides the path root, and
    // the root is pinned exactly once, before anything resolves a path.
    let cli = Cli::parse();
    let profile = cli.profile.clone();

    // Initialize the application. This also pins the process-wide path root
    // (`syscity::init_with_profile`), so the CLI's single-root contract is
    // established before any `dirs::` free function runs.
    if let Err(e) = syscity::init_with_profile(profile.as_deref()) {
        eprintln!("Failed to initialize: {}", e);
        std::process::exit(1);
    }

    // Run the CLI
    if let Err(e) = cli.run_parsed().await {
        handle_error(e);
    }
}

/// Handle an error and exit the application
fn handle_error(error: syscity::error::SyscityError) {
    use syscity::error::SyscityError;

    let exit_code = match &error {
        SyscityError::Config(_) => 2,
        SyscityError::Validation(_) => 3,
        SyscityError::NotFound { .. } => 4,
        SyscityError::ExternalService { .. } => 5,
        _ => 1,
    };

    // Use different formatting based on the error type
    match &error {
        SyscityError::Validation(msg) => {
            eprintln!("❌ Validation error: {}", msg);
        }
        SyscityError::NotFound { resource } => {
            eprintln!("🔍 Not found: {}", resource);
        }
        SyscityError::Config(e) => {
            eprintln!("⚙️  Configuration error: {}", e);
        }
        SyscityError::Io(e) => {
            eprintln!("📁 I/O error: {}", e);
        }
        SyscityError::Http(e) => {
            eprintln!("🌐 HTTP error: {}", e);
        }
        SyscityError::ExternalService { source, .. } => {
            eprintln!("🔌 External service error: {}", source);
        }
        _ => {
            eprintln!("💥 Error: {}", error);
        }
    }

    // Add helpful hints for common errors
    if let SyscityError::Config(_) = &error {
        eprintln!();
        eprintln!("Hint: Check your configuration file or environment variables.");
        eprintln!("      Run 'syscity config' to see the current configuration.");
    }

    std::process::exit(exit_code);
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_version_available() {
        assert!(!syscity::VERSION.is_empty());
    }
}
