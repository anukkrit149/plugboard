use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match wa_mcp::cli::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // MCP uses stdout, so errors always go to stderr.
            eprintln!("plugboard: {error}");
            ExitCode::FAILURE
        }
    }
}
