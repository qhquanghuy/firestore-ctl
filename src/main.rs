#![expect(clippy::print_stderr, reason = "main is the only place that prints")]

use std::io::{self, IsTerminal as _};
use std::ops::ControlFlow;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{CommandFactory as _, Parser as _};
use clap_complete::CompleteEnv;
use firectl::app::{self, AppError, Context, Output};
use firectl::cli::{Cli, Cmd, SKILL, apply_words, asks_for_skill, truncation_note};
use firectl::complete::{COMPLETE_VAR, registration_line, shells};
use firectl::domain::DbTarget;
use firectl::exit::exit_code;
use firectl::grpc;
use firectl::policy::{PolicyError, WritePolicy};
use firectl::render::{DocStream, render, render_error, render_with, sampling_note};

/// Flushed, because stdout is line-buffered even in a pipe. A closed pipe (`| head`) means the
/// reader went away, which is not an error worth reporting.
fn write_out(out: &mut impl io::Write, text: &str) -> ControlFlow<ExitCode> {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ControlFlow::Break(ExitCode::SUCCESS),
        Err(e) => {
            eprintln!("cannot write output: {e}");
            ControlFlow::Break(ExitCode::from(1))
        }
    }
}

fn emit(text: &str) -> ExitCode {
    match write_out(&mut io::stdout().lock(), text) {
        ControlFlow::Continue(()) => ExitCode::SUCCESS,
        ControlFlow::Break(code) => code,
    }
}

enum Done {
    /// Still to be rendered.
    Output(Output),
    /// A scan, printed as it arrived.
    Scanned(ExitCode),
}

fn fail(e: &AppError, target: &DbTarget) -> ExitCode {
    eprint!("{}", render_error(e, target));
    exit_code(e)
}

/// A malformed `FIRECTL_WRITABLE` only matters to writes:
/// they fail with it, while reads (which need no policy) go ahead read-only.
fn effective_policy(
    parsed: Result<WritePolicy, PolicyError>,
    is_write: bool,
) -> Result<WritePolicy, AppError> {
    match (parsed, is_write) {
        (Ok(policy), _) => Ok(policy),
        (Err(e), true) => Err(AppError::Policy(e)),
        (Err(_), false) => Ok(WritePolicy::default()),
    }
}

fn main() -> ExitCode {
    // Answers shell completion requests and exits. Must run outside the async runtime:
    // completers start their own.
    CompleteEnv::with_factory(Cli::command)
        .var(COMPLETE_VAR)
        .shells(shells())
        .complete();
    if asks_for_skill(std::env::args_os()) {
        return emit(SKILL);
    }
    run()
}

#[tokio::main(flavor = "current_thread")]
async fn run() -> ExitCode {
    let cli = Cli::parse();

    if let Cmd::Completions { shell } = &cli.cmd {
        return emit(&format!("{}\n", registration_line(*shell)));
    }

    let target = match cli.conn.target(|name| std::env::var(name).ok()) {
        Ok(Some(target)) => target,
        Ok(None) => Cli::command()
            .error(
                ErrorKind::MissingRequiredArgument,
                "the following required argument was not provided: --project <PROJECT> (or set FIRECTL_PROJECT)",
            )
            .exit(),
        Err(message) => Cli::command().error(ErrorKind::InvalidValue, message).exit(),
    };
    let deadline = match cli.conn.deadline(|name| std::env::var(name).ok()) {
        Ok(deadline) => deadline,
        Err(message) => Cli::command()
            .error(ErrorKind::InvalidValue, message)
            .exit(),
    };
    let opts = cli.render_opts(io::stdout().is_terminal());

    let is_write = cli.cmd.is_write();
    let default_limit = cli.cmd.uses_default_limit();
    let page_size = cli.page_size();
    let parsed = WritePolicy::from_env_value(std::env::var("FIRECTL_WRITABLE").ok().as_deref());
    let ctx = match effective_policy(parsed, is_write) {
        Ok(policy) => Context {
            target: target.clone(),
            policy,
        },
        Err(e) => return fail(&e, &target),
    };

    // A denied write must fail before `--data` is read from stdin or a file.
    if is_write && let Err(denied) = ctx.policy.authorize(&ctx.target) {
        return fail(&AppError::WritesDisabled(denied), &target);
    }

    let outcome = async {
        let request = cli.into_request(io::stdin().lock())?;
        let authorized = app::authorize(&ctx, request)?;
        let fs = if authorized.names_database() {
            grpc::connect(&target, deadline).await
        } else {
            grpc::connect_to_project(&target, deadline).await
        }
        .map_err(AppError::Gateway)?;
        if let Some((q, start)) = authorized.scan() {
            let mut stream = DocStream::new(opts, q.select.clone());
            let end = app::scan_from(&fs, q, start, page_size, |docs| {
                write_out(&mut io::stdout().lock(), &stream.page(&docs))
            })
            .await?;
            Ok(Done::Scanned(match end {
                ControlFlow::Continue(()) => emit(&stream.end()),
                ControlFlow::Break(code) => code,
            }))
        } else {
            app::run(&fs, authorized).await.map(Done::Output)
        }
    }
    .await;

    match outcome {
        Ok(Done::Output(output)) => {
            if let Some(note) = truncation_note(default_limit, &output) {
                eprint!("{note}");
            }
            if let Some(note) = sampling_note(&output, &opts) {
                eprint!("{note}");
            }
            if let Output::Preview(p) = &output {
                let words = p
                    .outcome
                    .as_ref()
                    .ok()
                    .and_then(|planned| apply_words(&planned.guarded, &p.target));
                let code = emit(&render_with(&output, words.as_deref(), &opts));
                // A predicted failure is the exit code, also when the reader went away.
                match &p.outcome {
                    Err(e) if code == ExitCode::SUCCESS => exit_code(&AppError::Gateway(e.clone())),
                    Ok(_) | Err(_) => code,
                }
            } else {
                emit(&render(&output, &opts))
            }
        }
        Ok(Done::Scanned(code)) => code,
        Err(e) => fail(&e, &target),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Fails {
        Write(io::ErrorKind),
        Flush(io::ErrorKind),
    }

    impl io::Write for Fails {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match self {
                Self::Write(kind) => Err((*kind).into()),
                Self::Flush(_) => Ok(buf.len()),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            match self {
                Self::Write(_) => Ok(()),
                Self::Flush(kind) => Err((*kind).into()),
            }
        }
    }

    #[test]
    fn write_out_breaks_with_exit_0_for_a_closed_reader_and_1_for_other_errors() {
        let mut out = Vec::new();
        assert_eq!(write_out(&mut out, "a\n"), ControlFlow::Continue(()));
        assert_eq!(out, b"a\n");

        let closed = ControlFlow::Break(ExitCode::SUCCESS);
        let broken = io::ErrorKind::BrokenPipe;
        assert_eq!(write_out(&mut Fails::Write(broken), "a\n"), closed);
        assert_eq!(write_out(&mut Fails::Flush(broken), "a\n"), closed);
        assert_eq!(
            write_out(&mut Fails::Write(io::ErrorKind::PermissionDenied), "a\n"),
            ControlFlow::Break(ExitCode::from(1))
        );
    }
}
