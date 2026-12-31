use lsp_server::Connection;
use std::error::Error;
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("rpcql-lsp: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let (connection, io_threads) = Connection::stdio();
    let capabilities = serde_json::to_value(rpcql_lsp::server_capabilities())?;
    let _init_params = connection.initialize(capabilities)?;
    rpcql_lsp::run_loop(&connection)?;
    io_threads.join()?;
    Ok(())
}
