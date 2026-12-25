use std::{env::current_exe, io, path::PathBuf};

use thiserror::Error;
use turborepo_telemetry::events::command::CommandEventBuilder;

use crate::cli::{CliCommand, Error as CliError};

#[derive(Debug, Error)]
pub enum Error {
    #[error("Could not get path to `turbo` binary: {source}")]
    NoCurrentExe {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
}

/// Prints the path to the `turbo` binary that is running.
pub(crate) struct Bin;

impl CliCommand for Bin {
    type Context = ();
    const NAME: &'static str = "bin";

    async fn run(self, (): (), _event: CommandEventBuilder) -> Result<i32, CliError> {
        print_current_exe(current_exe)?;
        Ok(0)
    }
}

fn print_current_exe(current_exe: impl FnOnce() -> io::Result<PathBuf>) -> Result<(), Error> {
    let path = current_exe().map_err(|source| crate::commands::bin::Error::NoCurrentExe {
        operation: "print_current_exe",
        source,
    })?;
    // NOTE: The Go version uses `base.UI.Output`, we should use the Rust equivalent
    // eventually.
    turborepo_stdio::stdoutln!("{}", path.to_string_lossy());

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{Error, print_current_exe};

    #[test]
    fn reports_when_the_binary_path_cannot_be_read() {
        let result = print_current_exe(|| Err(io::Error::new(io::ErrorKind::NotFound, "gone")));
        let Err(error) = result else {
            panic!("expected a missing binary path error");
        };
        assert!(matches!(error, Error::NoCurrentExe { .. }));
        assert_eq!(
            error.to_string(),
            "Could not get path to `turbo` binary: gone"
        );
    }
}
