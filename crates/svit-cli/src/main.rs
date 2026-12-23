use std::io::{self, Write};
use std::process::ExitCode;

use svit::{OpenAI, Reasoner};
use svit_cli::{Host, run};

#[tokio::main]
async fn main() -> ExitCode {
    let host = match Host::from_env() {
        Ok(host) => host.with_reasoner(|model| {
            OpenAI::from_env()
                .map(|provider| Reasoner::new(model, provider))
                .map_err(|error| error.to_string())
        }),
        Err(error) => return fail(&error),
    };
    // Lock stdout per write, not for the whole run: `svit serve` writes its
    // replies through Tokio's stdout, which would wait on a held lock forever.
    let mut out = io::stdout();
    match run(std::env::args().skip(1).collect(), &host, &mut out).await {
        Ok(()) => {
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        Err(error) => {
            let _ = out.flush();
            fail(&error)
        }
    }
}

fn fail(error: &str) -> ExitCode {
    eprintln!("svit: {error}");
    ExitCode::FAILURE
}
