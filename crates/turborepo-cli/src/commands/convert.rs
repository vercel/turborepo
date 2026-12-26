use std::{
    fs, io,
    path::Path,
    process::{Command, Stdio},
};

use turbopath::AbsoluteSystemPath;
use turborepo_repository::{
    package_manager::Family,
    workspace_conversion::{
        self, ConversionError, ConversionErrorKind, ConversionEvent, ConversionEventKind,
        ConversionOptions, ConvertTarget, LockfileStep, Project,
    },
};

use crate::{
    cli::{CliCommand, Error as CliError},
    commands::RepoCtx,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Conversion(#[from] ConversionError),
    #[error(
        "Unknown package manager: {0}. Supported package managers are npm, pnpm, yarn, bun, vlt, \
         nub, and aube."
    )]
    UnknownPackageManager(String),
    #[error("Failed to run `{program}`: {source}")]
    Command {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("`{program}` exited with status {status}")]
    CommandFailed { program: String, status: String },
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub(crate) struct Convert {
    pub to: String,
    pub dry: bool,
    pub skip_install: bool,
    pub ignore_unchanged_package_manager: bool,
}

impl CliCommand for Convert {
    type Context = RepoCtx;
    const NAME: &'static str = "convert";

    async fn run(
        self,
        ctx: RepoCtx,
        _event: turborepo_telemetry::events::command::CommandEventBuilder,
    ) -> Result<i32, CliError> {
        run(&ctx.repo_root, self.to.as_str(), &self)?;
        Ok(0)
    }
}

fn run(repo_root: &AbsoluteSystemPath, to: &str, args: &Convert) -> Result<(), Error> {
    let target_family =
        Family::parse(to).ok_or_else(|| Error::UnknownPackageManager(to.to_owned()))?;
    let project = Project::discover(repo_root.as_str())?;
    let options = ConversionOptions {
        dry: args.dry,
        skip_install: args.skip_install,
        ignore_unchanged_package_manager: args.ignore_unchanged_package_manager,
    };
    let version = probe_version(repo_root, target_family);
    let target = ConvertTarget {
        family: target_family,
        version,
    };

    turborepo_stdio::stdoutln!(
        "Converting project from {} to {}.",
        project.package_manager.name(),
        target.family.name()
    );

    let started = workspace_conversion::convert_start(&project, &target, options)?;
    print_events(&started.events);

    turborepo_stdio::stdoutln!("Installing dependencies");
    if options.skip_install {
        turborepo_stdio::stdoutln!("  - Skipping install");
    } else {
        let lockfile = workspace_conversion::convert_lock(&project, target.family, options)?;
        print_events(&lockfile.events);
        execute_lockfile_steps(repo_root, &lockfile.steps, options.dry)?;
        install(repo_root, &target, options.dry)?;
    }

    let finished = workspace_conversion::convert_finish(&project, &target, options)?;
    print_events(&finished.events);
    Ok(())
}

fn probe_version(repo_root: &AbsoluteSystemPath, family: Family) -> Option<String> {
    let output = Command::new(family.name())
        .arg("--version")
        .current_dir(repo_root.as_std_path())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    find_semver(&text)
}

fn find_semver(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() {
            continue;
        }
        let mut index = start;
        let mut groups = 0;
        loop {
            let digits_start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index == digits_start {
                break;
            }
            groups += 1;
            if groups == 3 {
                break;
            }
            if index < bytes.len() && bytes[index] == b'.' {
                index += 1;
            } else {
                break;
            }
        }
        if groups != 3 {
            continue;
        }
        if index < bytes.len() && bytes[index] == b'-' {
            index += 1;
            let prerelease_start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'.'
                    || bytes[index] == b'-')
            {
                index += 1;
            }
            if index == prerelease_start {
                index = prerelease_start - 1;
            }
        }
        return Some(text[start..index].to_string());
    }
    None
}

fn execute_lockfile_steps(
    repo_root: &AbsoluteSystemPath,
    steps: &[LockfileStep],
    dry: bool,
) -> Result<(), Error> {
    if dry {
        return Ok(());
    }
    for step in steps {
        match step {
            LockfileStep::RemoveFile { path } => match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            },
            LockfileStep::RunCommand { program, args } => {
                let _ = Command::new(program)
                    .args(args)
                    .current_dir(repo_root.as_std_path())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            LockfileStep::RunCommandToFile {
                program,
                args,
                output_path,
            } => {
                let Ok(output) = Command::new(program)
                    .args(args)
                    .current_dir(repo_root.as_std_path())
                    .stdin(Stdio::null())
                    .output()
                else {
                    continue;
                };
                if output.status.success() {
                    if let Some(parent) = Path::new(output_path).parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(output_path, output.stdout)?;
                }
            }
        }
    }
    Ok(())
}

fn install(repo_root: &AbsoluteSystemPath, target: &ConvertTarget, dry: bool) -> Result<(), Error> {
    let meta = workspace_conversion::install_meta(target.family, target.version.as_deref())
        .ok_or_else(|| {
            Error::Conversion(ConversionError::new(
                ConversionErrorKind::PackageManagerUnsupportedVersion,
                "Unsupported package manager version.",
            ))
        })?;
    turborepo_stdio_print_running(&meta.command, &meta.install_args);
    if dry {
        return Ok(());
    }
    let status = Command::new(&meta.command)
        .args(&meta.install_args)
        .current_dir(repo_root.as_std_path())
        .stdin(Stdio::null())
        .status()
        .map_err(|source| Error::Command {
            program: meta.command.clone(),
            source,
        })?;
    if !status.success() {
        return Err(Error::CommandFailed {
            program: meta.command,
            status: status.to_string(),
        });
    }
    Ok(())
}

fn turborepo_stdio_print_running(command: &str, args: &[String]) {
    turborepo_stdio::stdoutln!("  - running \"{} {}\"", command, args.join(" "));
}

fn print_events(events: &[ConversionEvent]) {
    for event in events {
        match event.kind {
            ConversionEventKind::Header => {
                turborepo_stdio::stdoutln!("{}", event.message);
            }
            ConversionEventKind::MainStep => {
                turborepo_stdio::stdoutln!();
                turborepo_stdio::stdoutln!("{}", event.message);
            }
            ConversionEventKind::RootHeader => {
                turborepo_stdio::stdoutln!();
                turborepo_stdio::stdoutln!("    Root:");
            }
            ConversionEventKind::RootStep | ConversionEventKind::WorkspaceStep => {
                turborepo_stdio::stdoutln!("      - {}", event.message);
            }
            ConversionEventKind::WorkspaceHeader => {
                turborepo_stdio::stdoutln!();
                turborepo_stdio::stdoutln!("    Workspaces:");
            }
            ConversionEventKind::SubStep => {
                turborepo_stdio::stdoutln!("  - {}", event.message);
            }
            ConversionEventKind::SubStepFailure => {
                turborepo_stdio::stdoutln!("  - ERROR | {}", event.message);
            }
            ConversionEventKind::BlankLine => {
                turborepo_stdio::stdoutln!();
            }
        }
    }
}
