use std::{future::Future, pin::Pin};

use turborepo_telemetry::events::{
    EventBuilder, command::CommandEventBuilder, generic::GenericEventBuilder,
};

use super::Error;

/// A command that dispatch can run with the start-up context it declares.
///
/// `Context` is the smallest tier of start-up state the command reads: `()`
/// for commands that need none, then the repository, configuration, or
/// resolved run options as commands require them.
pub(crate) trait CliCommand {
    type Context;

    /// The command name reported to telemetry.
    const NAME: &'static str;

    /// Runs the command and returns its process exit code.
    fn run(
        self,
        context: Self::Context,
        event: CommandEventBuilder,
    ) -> impl Future<Output = Result<i32, Error>>;
}

/// Starts the command's telemetry event before building its context, then runs
/// the command and returns its exit code or error.
pub(crate) fn dispatch<'a, C: CliCommand + 'a>(
    command: C,
    root_telemetry: &'a GenericEventBuilder,
    build_context: impl FnOnce() -> Result<C::Context, Error> + 'a,
) -> Pin<Box<impl Future<Output = Result<i32, Error>> + 'a>>
where
    C::Context: 'a,
{
    Box::pin(async move {
        let event = CommandEventBuilder::new(C::NAME, root_telemetry.telemetry())
            .with_parent(root_telemetry);
        event.track_call();
        let context = build_context()?;
        command.run(context, event).await
    })
}

/// A command that must finish before the runtime, telemetry, and version
/// banner start.
pub(crate) trait PreRuntimeCommand {
    type Context;
    type Error;

    /// Runs the command and returns its process exit code.
    fn run(self, context: Self::Context) -> Result<i32, Self::Error>;
}

/// Builds the command's context and runs it before runtime startup.
pub(crate) fn dispatch_pre_runtime<C: PreRuntimeCommand>(
    command: C,
    build_context: impl FnOnce() -> Result<C::Context, C::Error>,
) -> Result<i32, C::Error> {
    let context = build_context()?;
    command.run(context)
}

#[cfg(test)]
mod tests {
    use turborepo_telemetry::events::{command::CommandEventBuilder, generic::GenericEventBuilder};

    use super::{CliCommand, PreRuntimeCommand, dispatch, dispatch_pre_runtime};
    use crate::cli::Error;

    struct Exit(i32);

    impl CliCommand for Exit {
        type Context = ();
        const NAME: &'static str = "exit";

        async fn run(self, (): (), _event: CommandEventBuilder) -> Result<i32, Error> {
            Ok(self.0)
        }
    }

    struct Failing;

    impl CliCommand for Failing {
        type Context = ();
        const NAME: &'static str = "failing";

        async fn run(self, (): (), _event: CommandEventBuilder) -> Result<i32, Error> {
            Err(Error::NoCommand)
        }
    }

    struct NeedsContext;

    impl CliCommand for NeedsContext {
        type Context = u8;
        const NAME: &'static str = "needs-context";

        async fn run(self, code: u8, _event: CommandEventBuilder) -> Result<i32, Error> {
            Ok(i32::from(code))
        }
    }

    #[test]
    fn dispatch_returns_the_commands_exit_code() {
        let root = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());
        let result = futures::executor::block_on(dispatch(Exit(7), &root, || Ok(())));
        assert!(matches!(result, Ok(7)));
    }

    #[test]
    fn dispatch_passes_the_built_context_to_the_command() {
        let root = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());
        let result = futures::executor::block_on(dispatch(NeedsContext, &root, || Ok(9)));
        assert!(matches!(result, Ok(9)));
    }

    #[test]
    fn dispatch_propagates_a_command_error() {
        let root = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());
        let result = futures::executor::block_on(dispatch(Failing, &root, || Ok(())));
        assert!(matches!(result, Err(Error::NoCommand)));
    }

    #[test]
    fn dispatch_propagates_a_context_error_without_running_the_command() {
        let root = GenericEventBuilder::new(turborepo_telemetry::Telemetry::default());
        let result =
            futures::executor::block_on(dispatch(NeedsContext, &root, || Err(Error::NoCommand)));
        assert!(matches!(result, Err(Error::NoCommand)));
    }

    struct Immediate(i32);

    impl PreRuntimeCommand for Immediate {
        type Context = u8;
        type Error = Error;

        fn run(self, code: u8) -> Result<i32, Error> {
            Ok(self.0 + i32::from(code))
        }
    }

    #[test]
    fn dispatch_pre_runtime_passes_the_built_context_to_the_command() {
        let result = dispatch_pre_runtime(Immediate(7), || Ok(9));
        assert!(matches!(result, Ok(16)));
    }

    #[test]
    fn dispatch_pre_runtime_propagates_a_context_error_without_running_the_command() {
        let result = dispatch_pre_runtime(Immediate(7), || Err(Error::NoCommand));
        assert!(matches!(result, Err(Error::NoCommand)));
    }
}
