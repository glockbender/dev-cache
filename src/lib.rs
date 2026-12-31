//! `dev-cache` keeps rebuildable developer caches on an external APFS volume
//! behind one stable symlink, `~/dev-cache`, and falls back to a local folder
//! when the volume is absent. See `DESIGN.md` for the full model.

use std::process::ExitCode;

pub mod access;
pub mod adapter;
pub mod agent;
pub mod app;
pub mod cli;
pub mod codex;
mod detach;
pub mod doctor;
pub mod eject;
pub mod error;
pub mod events;
pub mod force;
pub mod fs;
pub mod goenv;
pub mod gotmp;
pub mod hook;
pub mod json;
mod listener;
pub mod lock;
pub mod logs;
pub mod ops;
pub mod output;
pub mod paths;
pub mod patience;
pub mod programs;
pub mod prune;
pub mod recovering;
pub mod recovery;
mod spotlight;
pub mod state;
pub mod status;
pub mod swiftpm;
pub mod switch;
pub mod sys;
pub mod tools;
mod update;
pub mod volume;
pub mod watch;
pub mod zshenv;

#[cfg(test)]
mod testutil;

/// Runs the command line and returns the process exit code.
#[must_use]
pub fn run_main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        // The agent hook: first, so that nothing else runs before it, and
        // whatever follows the word, since it must never fail the agent.
        [hook, ..] if hook == hook::ARG => return hook::main(),
        [cmd, _, watch @ ..] if cmd == "__listen" => {
            return listener::main(watch);
        }
        [probe, mount] if probe == sys::PROBE_ARG => {
            volume::answer_probe(std::path::Path::new(mount));
            return ExitCode::SUCCESS;
        }
        [probe, file] if probe == sys::INTERNAL_PROBE_ARG => {
            volume::answer_internal_probe(std::path::Path::new(file));
            return ExitCode::SUCCESS;
        }
        [probe, volumes, name, result, token] if probe == access::PROBE_ARG => {
            let path = std::path::Path::new;
            return match access::answer(path(volumes), name, path(result), token) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    output::emit_error(&e, false);
                    ExitCode::FAILURE
                }
            };
        }
        [notify, title, text] if notify == sys::NOTIFY_ARG => {
            sys::show_notification(title, text);
            return ExitCode::SUCCESS;
        }
        // Agent Watch's contract: its own output, exit codes and errors.
        [adapter, rest @ ..] if adapter == "adapter" => {
            // A sandbox that is refused ends the command before it runs a
            // thing.
            let sandbox = paths::adapter_sandbox(paths::env_var)
                .ok()
                .flatten()
                .or_else(|| std::env::var_os(sys::SANDBOX_ENV).map(std::path::PathBuf::from));
            let sys = sys::RealSys::new(sandbox);
            // Only the commands that take the lock and may reach the volume
            // get the watcher, as in a terminal.
            if let Ok(paths) = paths::Paths::from_env(paths::env_var)
                && let Some(paths) = adapter::watched(rest, &fs::RealFs, paths)
            {
                watch::start(paths, sys.clone(), cli::own_exe(), watch::Told::Adapter);
            }
            let env = adapter::Env {
                get: &paths::env_var,
                fs: &fs::RealFs,
                sys: &sys,
                exe: cli::own_exe(),
            };
            let out = adapter::run_with_output(
                rest,
                &env,
                &|line| output::emit_lines(std::slice::from_ref(line)),
                output::emit_lines,
            );
            return ExitCode::from(out.exit_code);
        }
        _ => {}
    }
    let json = args.iter().any(|a| a == "--json");
    match run(&args, &output::Terminal) {
        Ok(report) => {
            output::emit(&report, json);
            ExitCode::from(report.exit_code)
        }
        Err(err) => {
            output::emit_error(&err, json);
            ExitCode::from(err.exit_code())
        }
    }
}

/// Parses `args`, builds the real context from the environment and runs.
///
/// # Errors
/// Usage errors and whatever the command reports.
pub fn run(args: &[String], prompt: &dyn output::Prompt) -> error::Result<output::Report> {
    let cli = cli::parse(args)?;
    if matches!(
        cli.command,
        cli::Command::Help | cli::Command::Version | cli::Command::Tools
    ) {
        let paths = paths::Paths::new("/".into(), "/Volumes".into(), String::new());
        let ctx = app::Ctx {
            paths,
            fs: &fs::RealFs,
            sys: &sys::RealSys::default(),
            exe: cli::own_exe(),
        };
        return cli::execute(&ctx, &cli.command, prompt);
    }
    let base = paths::Paths::from_env(paths::env_var)?;
    let state = match state::State::load(&fs::RealFs, &base) {
        Err(e) if cli.command == cli::Command::Agent => {
            let ctx = app::Ctx {
                paths: base,
                fs: &fs::RealFs,
                sys: &sys::RealSys::default(),
                exe: cli::own_exe(),
            };
            return cli::agent_without_settings(&ctx, e);
        }
        loaded => loaded?,
    };
    let paths = match cli::volume_name(&cli.command, state.as_ref()) {
        Some(name) => base.with_volume_name(&name),
        None => base,
    };
    let sandbox = paths::adapter_sandbox(paths::env_var)?
        .or_else(|| std::env::var_os(sys::SANDBOX_ENV).map(std::path::PathBuf::from));
    let sys = sys::RealSys::new(sandbox);
    let ctx = app::Ctx {
        paths,
        fs: &fs::RealFs,
        sys: &sys,
        exe: cli::own_exe(),
    };
    if matches!(&cli.command, cli::Command::Update(_)) {
        // The parent must remain able to roll back even when a child hangs.
        return cli::execute(
            &ctx,
            &cli.command,
            if cli.json { &update::Silent } else { prompt },
        );
    }
    watch::start(
        ctx.paths.clone(),
        sys.clone(),
        ctx.exe.clone(),
        if matches!(cli.command, cli::Command::Agent | cli::Command::Clean) {
            watch::Told::Agent
        } else {
            watch::Told::Terminal {
                json: args.iter().any(|a| a == "--json"),
            }
        },
    );
    let prompt: &dyn output::Prompt =
        if cli.json && matches!(cli.command, cli::Command::Spotlight(_)) {
            &update::Silent
        } else {
            prompt
        };
    cli::execute(&ctx, &cli.command, prompt)
}
