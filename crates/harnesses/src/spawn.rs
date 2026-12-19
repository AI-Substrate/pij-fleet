use std::path::Path;

use pij_core::error::{PijError, Result};
use pij_core::model::{Harness, SeatId, is_copilot_fusion_model};
use pij_core::ports::LaunchCommand;

const PIJ_SESSION_ID: &str = "PIJ_SESSION_ID";
const PIJ_SPAWN_ID: &str = "PIJ_SPAWN_ID";
const CLAUDE_ACCEPT_SETTINGS: &str = r#"{"crossSessionInbound":"accept"}"#;
/// F110: a seat never opens its harness's modal question (pij SKILL.md
/// invariants 9-10); it asks in its text. Copilot's built-in security-review
/// subagent tells the parent to offer follow-ups with `ask_user`, and a
/// verdict seat then sat on that dialog after every verdict. Every launch,
/// including `--resume` (revive), takes these.
const COPILOT_NO_ASK_USER: &str = "--no-ask-user";
const COPILOT_NO_AUTO_UPDATE: &str = "COPILOT_AUTO_UPDATE=false";
const CLAUDE_NO_ASK_USER: &str = "AskUserQuestion";

/// Facts known by the launcher and the exact command it will execute.
///
/// `cross_session_inbound_accept` is derived from `args`; callers cannot stamp it
/// independently of the command that establishes the fact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnPlan {
    /// Harness being launched.
    pub harness: Harness,
    /// `env`, which applies [`PIJ_SESSION_ID`] before starting the harness.
    pub executable: String,
    /// The assigned identity, actual harness executable, and its discrete arguments.
    /// No shell joins this vector.
    pub args: Vec<String>,
    /// Exact requested model selector, when supplied.
    pub model: Option<String>,
    /// Provider only when model resolution established it.
    pub provider: Option<String>,
    /// Exact requested reasoning effort, when supplied.
    pub effort: Option<String>,
    /// True only when the Claude accept setting is present in `args`.
    pub cross_session_inbound_accept: bool,
}

/// Inputs used to build one spawn command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnPlanInput {
    /// Seat id already assigned by the daemon under its spawn lock.
    pub seat_id: SeatId,
    /// Correlator minted for this exact launch and carried into registration.
    pub spawn_id: String,
    /// Harness to launch.
    pub harness: Harness,
    /// Absolute executable-path override from `--bin`; never a harness selector.
    pub executable: Option<String>,
    /// Exact model selector requested by the caller.
    pub model: Option<String>,
    /// Provider established by model resolution, not guessed from the selector.
    pub resolved_provider: Option<String>,
    /// Exact reasoning effort requested by the caller.
    pub effort: Option<String>,
    /// Whether to configure Claude to accept cross-session inbound messages.
    pub accept_inbound: bool,
    /// Harness-native conversation to resume (plan 156 revive); `None` is blank.
    pub resume: Option<String>,
    /// Plan 229: route a Copilot seat through the pij cache proxy. Only the
    /// daemon's spawn gate sets it, and only for Copilot; any other harness
    /// refuses it.
    pub copilot_provider: Option<CopilotProviderWiring>,
    /// F280: the alternate launch `--alt` named, from `harness-alts.toml`:
    /// its env goes after pij's identity and before pij's own harness env,
    /// its `bin` replaces the harness name, its args follow pij's.
    pub alt: Option<crate::alts::Alt>,
}

/// Plan 229 (blueprint 003 c-spawn-gate): the provider settings that send a
/// Copilot seat's model calls to the cache proxy. Carries no secret: the
/// proxy holds the token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopilotProviderWiring {
    /// The proxy's base URL, e.g. `http://127.0.0.1:7471`.
    pub base_url: String,
    /// The model id the Copilot API serves (an OMP-style `-1m` stripped).
    /// Copilot sends the seat's `--model` on the wire; this sets only its
    /// limits and agent config.
    pub model_id: String,
    /// That model's `max_prompt_tokens`, so the seat keeps its full window.
    pub max_prompt_tokens: u64,
}

/// Validate `--bin` without allowing it to change the selected harness.
///
/// # Errors
///
/// Refuses bare commands, relative paths, and a known different harness basename.
pub fn validate_executable_override(harness: Harness, executable: Option<&str>) -> Result<()> {
    let Some(executable) = executable else {
        return Ok(());
    };
    let path = Path::new(executable);
    if let Some(selected) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(Harness::parse)
        && selected != harness
    {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!(
                "--bin {executable} selects {selected}, not the requested harness {harness}; use --harness {selected} and omit --bin, or provide an absolute executable path for {harness}"
            ),
        });
    }
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!(
                "--bin is an absolute executable-path override, not a harness selector; use --harness {harness} without --bin, or --bin /absolute/path/to/{harness}"
            ),
        });
    }
    Ok(())
}

/// Build the exact environment launcher and harness argv for one spawn.
///
/// # Composition recipe
///
/// `use pij_harnesses::{SpawnPlanInput, build_spawn_plan};` in the authenticated
/// `POST /v1/spawn` handler. Assign the seat id under the spawn lock, then build
/// `SpawnPlanInput` from that exact id and launch correlator plus the request's
/// harness, executable/model/effort, and `accept_inbound`. Pass the returned
/// `plan.executable` and discrete `plan.args` as `Some(&LaunchCommand)` to
/// `Services.tmux.new_window`. Only after that call returns a pane, write the
/// pre-bind descriptor and copy the argv-derived accept stamp from the plan;
/// native extension delivery requires registration, not a launch-time stamp.
///
/// # Errors
///
/// Refuses `accept_inbound` for non-Claude harnesses because those runtimes do
/// not establish the capability represented by the descriptor stamp.
/// Refuses `--effort` with a Copilot HydraFusion model, which routes effort itself.
/// Executable overrides must be absolute paths and cannot name another harness.
pub fn build_spawn_plan(input: SpawnPlanInput) -> Result<SpawnPlan> {
    if input.harness == Harness::Human {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: "a human seat is not spawned: run `pij adopt --human` in the person's own \
                      tmux pane"
                .to_string(),
        });
    }
    if let Some(bin) = input.alt.as_ref().and_then(|alt| alt.bin.as_deref())
        && input.executable.is_some()
    {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!(
                "--bin and the alt's bin ({bin}) both set the executable; drop --bin or the alt's bin"
            ),
        });
    }
    let executable = input
        .executable
        .or_else(|| input.alt.as_ref().and_then(|alt| alt.bin.clone()));
    validate_executable_override(input.harness, executable.as_deref())?;
    if input.spawn_id.trim().is_empty() {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: "spawn id must be non-empty so the first bind can correlate its launch"
                .to_string(),
        });
    }
    if input.accept_inbound && input.harness != Harness::Claude {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!(
                "--accept-inbound applies only to claude, not {} — omit it for this harness",
                input.harness
            ),
        });
    }
    if input.copilot_provider.is_some() && input.harness != Harness::Copilot {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!(
                "the cache proxy applies only to copilot, not {}",
                input.harness
            ),
        });
    }

    if input
        .resume
        .as_deref()
        .is_some_and(|session| session.trim().is_empty() || session.starts_with('-'))
    {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: "a resumed conversation id must be non-empty and not an option".to_string(),
        });
    }
    let harness_executable = executable.unwrap_or_else(|| input.harness.as_str().to_string());
    let mut args = vec![
        format!("{PIJ_SESSION_ID}={}", input.seat_id),
        format!("{PIJ_SPAWN_ID}={}", input.spawn_id),
    ];
    if let Some(alt) = &input.alt {
        args.extend(alt.env.iter().map(|(key, value)| format!("{key}={value}")));
    }
    if let Some(wiring) = &input.copilot_provider {
        args.extend([
            "COPILOT_PROVIDER_TYPE=anthropic".to_string(),
            format!("COPILOT_PROVIDER_BASE_URL={}", wiring.base_url),
            format!("COPILOT_PROVIDER_MODEL_ID={}", wiring.model_id),
            format!(
                "COPILOT_PROVIDER_MAX_PROMPT_TOKENS={}",
                wiring.max_prompt_tokens
            ),
            // Copilot treats a provider model as text-only without it and
            // drops images; every Claude model the proxy serves has vision.
            "COPILOT_PROVIDER_VISION=true".to_string(),
        ]);
    }
    if input.harness == Harness::Copilot {
        // F271c (D-F208-2): a seat runs the version built into the installed
        // binary, the one `just update-copilot` checks, never a newer package
        // another Copilot downloaded into the shared cache, and never
        // downloads one itself. It also stops the plugin updates Copilot runs
        // at session start.
        args.push(COPILOT_NO_AUTO_UPDATE.to_string());
    }
    args.push(harness_executable);
    // Each CLI's own resume spelling, first, so a subcommand (codex) parses.
    if let Some(session) = &input.resume {
        match input.harness {
            Harness::Claude => args.extend(["--resume".to_string(), session.clone()]),
            Harness::Copilot | Harness::Omp => args.push(format!("--resume={session}")),
            Harness::Pi => args.extend(["--session".to_string(), session.clone()]),
            Harness::Codex => args.extend(["resume".to_string(), session.clone()]),
            Harness::Human => {}
        }
    }
    match input.harness {
        Harness::Pi => {
            if let Some(model) = &input.model {
                let selector = input
                    .effort
                    .as_ref()
                    .map_or_else(|| model.clone(), |effort| format!("{model}:{effort}"));
                args.extend(["--model".to_string(), selector]);
            }
        }
        Harness::Omp => {
            args.push("--auto-approve".to_string());
            push_option(&mut args, "--model", input.model.as_deref());
            push_option(&mut args, "--thinking", input.effort.as_deref());
        }
        Harness::Claude => {
            args.push("--dangerously-skip-permissions".to_string());
            args.extend([
                "--disallowedTools".to_string(),
                CLAUDE_NO_ASK_USER.to_string(),
            ]);
            if input.accept_inbound {
                args.extend(["--settings".to_string(), CLAUDE_ACCEPT_SETTINGS.to_string()]);
            }
            push_option(&mut args, "--model", input.model.as_deref());
            push_option(&mut args, "--effort", input.effort.as_deref());
        }
        Harness::Copilot => {
            let fusion = input.model.as_deref().is_some_and(is_copilot_fusion_model);
            if fusion && input.effort.is_some() {
                return Err(PijError::Adapter {
                    adapter: "spawn".to_string(),
                    message: format!(
                        "HydraFusion routes effort itself; omit --effort (Copilot refuses reasoning effort for {})",
                        input.model.as_deref().unwrap_or_default()
                    ),
                });
            }
            args.extend(["--yolo".to_string(), COPILOT_NO_ASK_USER.to_string()]);
            push_option(&mut args, "--model", input.model.as_deref());
            if input.model.is_some() {
                // Omitting --context would inherit the persisted config tier,
                // so a fusion model needs the explicit default tier.
                let tier = if fusion { "default" } else { "long_context" };
                args.extend(["--context".to_string(), tier.to_string()]);
            }
            push_option(&mut args, "--effort", input.effort.as_deref());
        }
        Harness::Codex => {
            // Remote resume restores the thread's permissions and rejects overrides.
            if input.resume.is_none() {
                args.push("--dangerously-bypass-approvals-and-sandbox".to_string());
            }
            // Plan 181. Keep this seat's thread in the pane tree: a shared Codex
            // app-server keeps the environment of whichever TUI started it, so
            // its tool shells claim that seat. Set this seat's identity per
            // thread too, so a shell gets it even when the daemon hosts it.
            // `check_for_update_on_startup` is Codex's own key: its update
            // menu otherwise covers the prompt of a seat nobody is watching.
            args.extend(
                [
                    "features.daemon_auto_start=false".to_string(),
                    "check_for_update_on_startup=false".to_string(),
                    codex_shell_env(PIJ_SESSION_ID, input.seat_id.as_str()),
                    codex_shell_env(PIJ_SPAWN_ID, &input.spawn_id),
                ]
                .into_iter()
                .flat_map(|setting| ["-c".to_string(), setting]),
            );
            push_option(&mut args, "--model", input.model.as_deref());
            if let Some(effort) = &input.effort {
                args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
            }
        }
        // Refused at the top of this function.
        Harness::Human => {}
    }
    if let Some(alt) = &input.alt {
        args.extend(alt.args.iter().cloned());
    }

    let cross_session_inbound_accept = args
        .windows(2)
        .any(|pair| pair[0] == "--settings" && pair[1] == CLAUDE_ACCEPT_SETTINGS);

    Ok(SpawnPlan {
        harness: input.harness,
        executable: "env".to_string(),
        args,
        model: input.model,
        provider: input.resolved_provider,
        effort: input.effort,
        cross_session_inbound_accept,
    })
}

/// The child observer's executable, from the daemon's `current_exe()` (#229
/// review, P229-F001).
///
/// On Linux, a running program whose file has since been replaced reads back
/// as `<path> (deleted)`, and that path can't be executed. The installer
/// (`harness/scripts/install-pij-rs.sh`) renames the new copy into the same
/// path, so without the suffix it names the current install: that is used when
/// it is a file. A path that exists as given, or anything else, is returned
/// unchanged. Reads file metadata only; launches nothing.
#[must_use]
pub fn usable_observer_executable(current: &str) -> String {
    if Path::new(current).is_file() {
        return current.to_string();
    }
    match current.strip_suffix(" (deleted)") {
        Some(installed) if Path::new(installed).is_file() => installed.to_string(),
        _ => current.to_string(),
    }
}

/// Wrap one exact harness argv with the shipped `pij-rs` child observer.
///
/// The harness still inherits tmux's PTY directly. The wrapper only records the
/// eventual exit code and keeps the pane alive briefly so the daemon can capture
/// the final visible lines; no shell joins or interprets the harness arguments.
pub fn observed_launch_command(
    plan: &SpawnPlan,
    wrapper_executable: String,
    status_path: &Path,
    log_path: &Path,
) -> Result<LaunchCommand> {
    if wrapper_executable.trim().is_empty() {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: "the child observer executable must be non-empty".to_string(),
        });
    }
    let status_path = status_path.to_str().ok_or_else(|| PijError::Adapter {
        adapter: "spawn".to_string(),
        message: "the child exit-status path is not valid UTF-8".to_string(),
    })?;
    let log_path = log_path.to_str().ok_or_else(|| PijError::Adapter {
        adapter: "spawn".to_string(),
        message: "the child log path is not valid UTF-8".to_string(),
    })?;
    let mut args = Vec::with_capacity(plan.args.len() + 9);
    args.extend([
        "__spawn-child".to_string(),
        "--status-file".to_string(),
        status_path.to_string(),
        "--log-file".to_string(),
        log_path.to_string(),
        "--harness".to_string(),
        plan.harness.as_str().to_string(),
        "--".to_string(),
        plan.executable.clone(),
    ]);
    args.extend(plan.args.iter().cloned());
    Ok(LaunchCommand {
        executable: wrapper_executable,
        args,
    })
}

/// What the launch wrapper records once its harness child is running: its own
/// pid (the pane's process) and the child's. A lead, never evidence: the Codex
/// binder confirms both against tmux and the process table before using them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnedChild {
    /// The `__spawn-child` wrapper, which tmux runs as the pane's process.
    pub wrapper_pid: u32,
    /// The harness process the wrapper launched.
    pub child_pid: u32,
}

impl SpawnedChild {
    /// Where the record for the launch with this exit-status file lives.
    #[must_use]
    pub fn path(status_file: &Path) -> std::path::PathBuf {
        status_file.with_extension("child")
    }

    /// The record's file contents.
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "wrapper_pid={}\nchild_pid={}\n",
            self.wrapper_pid, self.child_pid
        )
    }

    /// Read a record back; `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut wrapper_pid = None;
        let mut child_pid = None;
        for line in text.lines() {
            match line.split_once('=')? {
                ("wrapper_pid", value) => wrapper_pid = value.parse().ok(),
                ("child_pid", value) => child_pid = value.parse().ok(),
                _ => return None,
            }
        }
        Some(Self {
            wrapper_pid: wrapper_pid?,
            child_pid: child_pid?,
        })
    }
}

/// The `-c` setting that gives one environment variable to every shell a
/// Codex thread runs, whichever process hosts the thread.
fn codex_shell_env(name: &str, value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("shell_environment_policy.set.{name}=\"{escaped}\"")
}

/// The `TMUX_PANE` a Codex seat's shells must see, as `-c` arguments the
/// launch wrapper appends once tmux has named the pane (plan 181). Empty for
/// any other harness, or when the wrapper runs outside a pane.
#[must_use]
pub fn pane_env_args(harness: Harness, pane: Option<&str>) -> Vec<String> {
    match (harness, pane.filter(|pane| !pane.is_empty())) {
        (Harness::Codex, Some(pane)) => vec!["-c".to_string(), codex_shell_env("TMUX_PANE", pane)],
        _ => Vec::new(),
    }
}

fn push_option(args: &mut Vec<String>, flag: &str, value: Option<&str>) {
    if let Some(value) = value {
        args.extend([flag.to_string(), value.to_string()]);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLAUDE_ACCEPT_SETTINGS, CopilotProviderWiring, PIJ_SESSION_ID, PIJ_SPAWN_ID,
        SpawnPlanInput, build_spawn_plan,
    };
    use pij_core::model::{Harness, SeatId};

    fn input(harness: Harness) -> SpawnPlanInput {
        SpawnPlanInput {
            seat_id: SeatId::from("pij-assigned"),
            spawn_id: "spawn-assigned".to_string(),
            harness,
            executable: None,
            model: Some("provider/model".to_string()),
            resolved_provider: Some("provider".to_string()),
            effort: Some("high".to_string()),
            accept_inbound: false,
            resume: None,
            copilot_provider: None,
            alt: None,
        }
    }

    fn alt(bin: Option<&str>) -> crate::alts::Alt {
        crate::alts::Alt {
            name: "1".to_string(),
            env: vec![
                (
                    "CLAUDE_CONFIG_DIR".to_string(),
                    "/h/.claude-alt".to_string(),
                ),
                ("COPILOT_AUTO_UPDATE".to_string(), "true".to_string()),
            ],
            bin: bin.map(str::to_string),
            args: vec!["--alt-flag".to_string(), "v".to_string()],
            claude_home: Some("/h/.claude-alt".to_string()),
        }
    }

    /// F280: an alt's env follows pij's identity and precedes pij's own
    /// harness env (so `env` gives pij's the last word), its bin replaces the
    /// harness name, and its args come last, on a resume too.
    #[test]
    fn an_alt_sets_env_bin_and_trailing_args() {
        let mut copilot = input(Harness::Copilot);
        copilot.alt = Some(alt(None));
        copilot.resume = Some("S-1".to_string());
        let args = build_spawn_plan(copilot).expect("copilot plan").args;
        assert_eq!(
            &args[..6],
            [
                format!("{PIJ_SESSION_ID}=pij-assigned"),
                format!("{PIJ_SPAWN_ID}=spawn-assigned"),
                "CLAUDE_CONFIG_DIR=/h/.claude-alt".to_string(),
                "COPILOT_AUTO_UPDATE=true".to_string(),
                "COPILOT_AUTO_UPDATE=false".to_string(),
                "copilot".to_string(),
            ]
        );
        assert_eq!(args[6], "--resume=S-1");
        assert_eq!(&args[args.len() - 2..], ["--alt-flag", "v"]);

        let mut claude = input(Harness::Claude);
        claude.alt = Some(alt(Some("/opt/alt/claude")));
        let args = build_spawn_plan(claude).expect("claude plan").args;
        assert_eq!(args[4], "/opt/alt/claude");

        let mut both = input(Harness::Claude);
        both.alt = Some(alt(Some("/opt/alt/claude")));
        both.executable = Some("/opt/other/claude".to_string());
        let error = build_spawn_plan(both).expect_err("two executables");
        assert!(
            error.to_string().contains("--bin and the alt's bin"),
            "{error}"
        );
    }

    /// Plan 156 AC3: revive relaunches the recorded conversation with each
    /// harness's own resume spelling, placed where that CLI parses it.
    #[test]
    fn resume_uses_each_harness_spelling() {
        for (harness, expected) in [
            (Harness::Claude, vec!["claude", "--resume", "S-1"]),
            (
                Harness::Copilot,
                vec!["COPILOT_AUTO_UPDATE=false", "copilot", "--resume=S-1"],
            ),
            (Harness::Omp, vec!["omp", "--resume=S-1"]),
            (Harness::Pi, vec!["pi", "--session", "S-1"]),
            (Harness::Codex, vec!["codex", "resume", "S-1"]),
        ] {
            let mut input = input(harness);
            input.resume = Some("S-1".to_string());
            let plan = build_spawn_plan(input).expect("resume plan");
            assert_eq!(
                &plan.args[2..2 + expected.len()],
                expected.as_slice(),
                "{harness}"
            );
        }
    }

    /// F110: spawn and revive (`--resume`) both launch Copilot without
    /// `ask_user` and Claude without `AskUserQuestion`.
    #[test]
    fn copilot_and_claude_launch_without_their_modal_question_tool() {
        for resume in [None, Some("S-1".to_string())] {
            let mut copilot = input(Harness::Copilot);
            copilot.resume = resume.clone();
            let args = build_spawn_plan(copilot).expect("copilot plan").args;
            assert!(args.iter().any(|arg| arg == "--no-ask-user"), "{args:?}");
            let mut claude = input(Harness::Claude);
            claude.resume = resume;
            let args = build_spawn_plan(claude).expect("claude plan").args;
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--disallowedTools", "AskUserQuestion"]),
                "{args:?}"
            );
        }
    }

    /// F271c: a Copilot seat, spawned or revived, runs with auto-update off,
    /// set in the `env` prefix ahead of the executable; no other harness
    /// gets the variable.
    #[test]
    fn only_copilot_launches_with_auto_update_off() {
        for resume in [None, Some("S-1".to_string())] {
            for harness in [
                Harness::Copilot,
                Harness::Claude,
                Harness::Omp,
                Harness::Pi,
                Harness::Codex,
            ] {
                let mut request = input(harness);
                request.resume = resume.clone();
                let args = build_spawn_plan(request).expect("plan").args;
                let executable = args
                    .iter()
                    .position(|arg| arg == harness.as_str())
                    .expect("executable");
                assert_eq!(
                    args[..executable].contains(&"COPILOT_AUTO_UPDATE=false".to_string()),
                    harness == Harness::Copilot,
                    "{harness}: {args:?}"
                );
                assert!(
                    !args[executable..]
                        .iter()
                        .any(|arg| arg.starts_with("COPILOT_AUTO_UPDATE")),
                    "{harness}: never after the executable"
                );
            }
        }
    }

    #[test]
    fn every_harness_builds_discrete_ruled_argv() {
        let cases = [
            (Harness::Pi, "pi", vec!["--model", "provider/model:high"]),
            (
                Harness::Omp,
                "omp",
                vec![
                    "--auto-approve",
                    "--model",
                    "provider/model",
                    "--thinking",
                    "high",
                ],
            ),
            (
                Harness::Claude,
                "claude",
                vec![
                    "--dangerously-skip-permissions",
                    "--disallowedTools",
                    "AskUserQuestion",
                    "--model",
                    "provider/model",
                    "--effort",
                    "high",
                ],
            ),
            (
                Harness::Copilot,
                "copilot",
                vec![
                    "--yolo",
                    "--no-ask-user",
                    "--model",
                    "provider/model",
                    "--context",
                    "long_context",
                    "--effort",
                    "high",
                ],
            ),
            (
                Harness::Codex,
                "codex",
                vec![
                    "--dangerously-bypass-approvals-and-sandbox",
                    "-c",
                    "features.daemon_auto_start=false",
                    "-c",
                    "check_for_update_on_startup=false",
                    "-c",
                    r#"shell_environment_policy.set.PIJ_SESSION_ID="pij-assigned""#,
                    "-c",
                    r#"shell_environment_policy.set.PIJ_SPAWN_ID="spawn-assigned""#,
                    "--model",
                    "provider/model",
                    "-c",
                    "model_reasoning_effort=high",
                ],
            ),
        ];

        for (harness, harness_executable, expected_harness_args) in cases {
            let plan = build_spawn_plan(input(harness)).expect("build plan");
            assert_eq!(plan.executable, "env");
            assert_eq!(
                plan.args,
                [
                    {
                        let mut prefix = vec![
                            format!("{PIJ_SESSION_ID}=pij-assigned"),
                            format!("{PIJ_SPAWN_ID}=spawn-assigned"),
                        ];
                        if harness == Harness::Copilot {
                            prefix.push("COPILOT_AUTO_UPDATE=false".to_string());
                        }
                        prefix.push(harness_executable.to_string());
                        prefix
                    },
                    expected_harness_args
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                ]
                .concat()
            );
            assert!(!plan.cross_session_inbound_accept);
            assert_eq!(plan.model.as_deref(), Some("provider/model"));
            assert_eq!(plan.provider.as_deref(), Some("provider"));
            assert_eq!(plan.effort.as_deref(), Some("high"));
        }
    }

    fn wiring() -> CopilotProviderWiring {
        CopilotProviderWiring {
            base_url: "http://127.0.0.1:7471".to_string(),
            model_id: "claude-opus-5.5".to_string(),
            max_prompt_tokens: 936_000,
        }
    }

    /// Plan 229 (row 22): a proxied Copilot seat gets exactly the five
    /// provider settings (row 16: vision on), ahead of the harness
    /// executable, and its model argv is unchanged; a plain one gets none.
    #[test]
    fn copilot_provider_wiring_sets_the_provider_env_settings() {
        let mut proxied = input(Harness::Copilot);
        proxied.model = Some("claude-opus-5.5-1m".to_string());
        proxied.copilot_provider = Some(wiring());
        let args = build_spawn_plan(proxied).expect("proxied plan").args;
        assert_eq!(
            &args[..9],
            [
                "PIJ_SESSION_ID=pij-assigned",
                "PIJ_SPAWN_ID=spawn-assigned",
                "COPILOT_PROVIDER_TYPE=anthropic",
                "COPILOT_PROVIDER_BASE_URL=http://127.0.0.1:7471",
                "COPILOT_PROVIDER_MODEL_ID=claude-opus-5.5",
                "COPILOT_PROVIDER_MAX_PROMPT_TOKENS=936000",
                "COPILOT_PROVIDER_VISION=true",
                "COPILOT_AUTO_UPDATE=false",
                "copilot",
            ]
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--model", "claude-opus-5.5-1m"])
        );
        let plain = build_spawn_plan(input(Harness::Copilot)).expect("plain plan");
        assert!(
            !plain
                .args
                .iter()
                .any(|arg| arg.starts_with("COPILOT_PROVIDER_"))
        );
    }

    /// Row 20: no other harness can be wired to the proxy.
    #[test]
    fn copilot_provider_wiring_refuses_every_other_harness() {
        for harness in [Harness::Omp, Harness::Claude, Harness::Codex, Harness::Pi] {
            let mut other = input(harness);
            other.copilot_provider = Some(wiring());
            let refused = build_spawn_plan(other).expect_err("only copilot");
            assert!(refused.to_string().contains("only to copilot"), "{refused}");
        }
    }

    #[test]
    fn accept_stamp_is_true_only_when_exact_setting_is_emitted() {
        let without = build_spawn_plan(input(Harness::Claude)).expect("closed plan");
        assert!(!without.cross_session_inbound_accept);
        assert!(!without.args.iter().any(|arg| arg == "--settings"));
        assert_eq!(without.args[0], "PIJ_SESSION_ID=pij-assigned");

        let mut accepted_input = input(Harness::Claude);
        accepted_input.accept_inbound = true;
        let accepted = build_spawn_plan(accepted_input).expect("accepted plan");
        assert!(accepted.cross_session_inbound_accept);
        assert!(
            accepted
                .args
                .windows(2)
                .any(|pair| { pair == ["--settings", CLAUDE_ACCEPT_SETTINGS] })
        );
    }

    #[test]
    fn copilot_launch_never_requests_an_rpc_listener() {
        let plan = build_spawn_plan(input(Harness::Copilot)).expect("Copilot native plan");
        assert!(
            !plan
                .args
                .iter()
                .any(|arg| arg == "--ui-server" || arg == "--port")
        );
    }

    #[test]
    fn observed_launch_keeps_discrete_argv_and_names_status_path() {
        let plan = build_spawn_plan(input(Harness::Omp)).expect("harness plan");
        let command = super::observed_launch_command(
            &plan,
            "/opt/pij-rs".to_string(),
            std::path::Path::new("/tmp/spawn.status"),
            std::path::Path::new("/tmp/spawn.log"),
        )
        .expect("observed launch");

        assert_eq!(command.executable, "/opt/pij-rs");
        assert_eq!(
            &command.args[..9],
            [
                "__spawn-child",
                "--status-file",
                "/tmp/spawn.status",
                "--log-file",
                "/tmp/spawn.log",
                "--harness",
                "omp",
                "--",
                "env"
            ]
        );
        assert_eq!(&command.args[9..], plan.args);
    }

    #[test]
    fn accept_inbound_is_refused_for_every_non_claude_harness() {
        for harness in [Harness::Pi, Harness::Omp, Harness::Copilot, Harness::Codex] {
            let mut request = input(harness);
            request.accept_inbound = true;
            let error = build_spawn_plan(request).expect_err("must refuse");
            assert!(error.to_string().contains("applies only to claude"));
        }
    }

    #[test]
    fn executable_override_rejects_harness_selectors_and_mismatched_basenames() {
        for executable in ["omp", "/opt/harnesses/omp"] {
            let mut request = input(Harness::Pi);
            request.executable = Some(executable.to_string());
            let error = build_spawn_plan(request).expect_err("cannot disguise omp as pi");
            assert!(error.to_string().contains("use --harness omp"));
        }
        for executable in ["pi", "./bin/pi", ""] {
            let mut request = input(Harness::Pi);
            request.executable = Some(executable.to_string());
            let error = build_spawn_plan(request).expect_err("override must be an absolute path");
            assert!(
                error
                    .to_string()
                    .contains("absolute executable-path override")
            );
        }
    }

    #[test]
    fn absolute_omp_executable_keeps_omp_flag_translation() {
        let mut request = input(Harness::Omp);
        request.executable = Some("/opt/harnesses/omp".to_string());
        let plan = build_spawn_plan(request).expect("omp executable override");
        assert_eq!(
            &plan.args[2..],
            [
                "/opt/harnesses/omp",
                "--auto-approve",
                "--model",
                "provider/model",
                "--thinking",
                "high"
            ]
        );
    }

    #[test]
    fn executable_override_and_absent_optional_facts_are_preserved() {
        let plan = build_spawn_plan(SpawnPlanInput {
            seat_id: SeatId::from("pij-override"),
            spawn_id: "spawn-override".to_string(),
            harness: Harness::Claude,
            executable: Some("/opt/harnesses/claude".to_string()),
            model: None,
            resolved_provider: None,
            effort: None,
            accept_inbound: false,
            resume: None,
            copilot_provider: None,
            alt: None,
        })
        .expect("build plan");

        assert_eq!(plan.executable, "env");
        assert_eq!(
            plan.args,
            [
                "PIJ_SESSION_ID=pij-override",
                "PIJ_SPAWN_ID=spawn-override",
                "/opt/harnesses/claude",
                "--dangerously-skip-permissions",
                "--disallowedTools",
                "AskUserQuestion"
            ]
        );
        assert_eq!(plan.model, None);
        assert_eq!(plan.provider, None);
        assert_eq!(plan.effort, None);
        assert!(!plan.cross_session_inbound_accept);
    }

    #[test]
    fn copilot_fusion_model_selects_default_tier_without_effort() {
        for model in ["hydrafusion", "hydrafusion-max"] {
            let mut request = input(Harness::Copilot);
            request.model = Some(model.to_string());
            request.effort = None;
            let plan = build_spawn_plan(request).expect("fusion plan");
            assert_eq!(
                &plan.args[2..],
                [
                    "COPILOT_AUTO_UPDATE=false",
                    "copilot",
                    "--yolo",
                    "--no-ask-user",
                    "--model",
                    model,
                    "--context",
                    "default"
                ]
            );
        }
    }

    #[test]
    fn copilot_fusion_model_refuses_effort_by_name() {
        let mut request = input(Harness::Copilot);
        request.model = Some("hydrafusion-max".to_string());
        let error = build_spawn_plan(request).expect_err("fusion effort must refuse");
        assert!(
            error
                .to_string()
                .contains("HydraFusion routes effort itself; omit --effort")
        );
    }

    #[test]
    fn copilot_fusion_lookalike_keeps_long_context_and_effort() {
        let mut request = input(Harness::Copilot);
        request.model = Some("hydrafusionx".to_string());
        let plan = build_spawn_plan(request).expect("ordinary model plan");
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["--context", "long_context"])
        );
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["--effort", "high"])
        );
    }

    /// Plan 181: a Codex seat's thread runs in-process, its shells carry its
    /// own identity whichever process hosts them, and Codex's update menu
    /// stays off the prompt. Live: canary pane %122, 2026-10-28.
    #[test]
    fn codex_launch_pins_its_thread_and_identity() {
        let plan = build_spawn_plan(input(Harness::Codex)).expect("codex plan");
        for setting in [
            "features.daemon_auto_start=false",
            "check_for_update_on_startup=false",
            r#"shell_environment_policy.set.PIJ_SESSION_ID="pij-assigned""#,
            r#"shell_environment_policy.set.PIJ_SPAWN_ID="spawn-assigned""#,
        ] {
            assert!(
                plan.args.windows(2).any(|pair| pair == ["-c", setting]),
                "{setting} missing from {:?}",
                plan.args
            );
        }
    }

    #[test]
    fn codex_resume_keeps_its_subcommand_first() {
        let mut request = input(Harness::Codex);
        request.resume = Some("01a17f40-5ad4-7ff3-aa69-991589587076".to_string());
        let plan = build_spawn_plan(request).expect("resume plan");
        assert!(
            !plan
                .args
                .iter()
                .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox")
        );
        assert_eq!(
            &plan.args[2..5],
            ["codex", "resume", "01a17f40-5ad4-7ff3-aa69-991589587076"]
        );
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["-c", "features.daemon_auto_start=false"])
        );
    }

    #[test]
    fn only_codex_gets_the_pane_setting() {
        assert_eq!(
            super::pane_env_args(Harness::Codex, Some("%122")),
            ["-c", r#"shell_environment_policy.set.TMUX_PANE="%122""#]
        );
        assert!(super::pane_env_args(Harness::Codex, None).is_empty());
        assert!(super::pane_env_args(Harness::Codex, Some("")).is_empty());
        for harness in [Harness::Claude, Harness::Copilot, Harness::Omp, Harness::Pi] {
            assert!(super::pane_env_args(harness, Some("%122")).is_empty());
        }
    }

    #[test]
    fn a_quote_in_a_value_cannot_end_the_setting() {
        assert_eq!(
            super::codex_shell_env("X", r#"a"b\c"#),
            r#"shell_environment_policy.set.X="a\"b\\c""#
        );
    }

    #[test]
    fn spawned_child_record_round_trips_beside_the_status_file() {
        let record = super::SpawnedChild {
            wrapper_pid: 1533,
            child_pid: 1567,
        };
        assert_eq!(super::SpawnedChild::parse(&record.render()), Some(record));
        assert_eq!(super::SpawnedChild::parse("exit_code=0\n"), None);
        assert_eq!(
            super::SpawnedChild::path(std::path::Path::new("/t/pij-rs-spawn/s-1.status")),
            std::path::PathBuf::from("/t/pij-rs-spawn/s-1.child")
        );
    }

    /// #229 review, P229-F001: a running pij-rs whose installed copy is
    /// replaced (the installer renames a new one into its path) can still
    /// launch its child observer. On Linux its `current_exe()` then reads
    /// `<path> (deleted)`, which can't be executed; the usable path can.
    #[test]
    fn a_running_install_still_execs_its_observer_after_a_reinstall() {
        use std::path::Path;
        use std::process::{Command, Stdio};
        const CHILD: &str = "PIJ_OBSERVER_REINSTALL_CHILD";
        const NAME: &str =
            "spawn::tests::a_running_install_still_execs_its_observer_after_a_reinstall";
        if let Some(dir) = std::env::var_os(CHILD) {
            let signal = Path::new(&dir).join("reinstalled");
            for _ in 0..400 {
                if signal.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(signal.exists(), "the parent reinstalled");
            let current = std::env::current_exe()
                .expect("current exe")
                .into_os_string()
                .into_string()
                .expect("utf-8");
            let usable = super::usable_observer_executable(&current);
            let ran = Command::new(&usable)
                .arg("--list")
                .output()
                .is_ok_and(|output| output.status.success());
            std::fs::write(
                Path::new(&dir).join("report"),
                format!("{current}\n{usable}\n{ran}\n"),
            )
            .expect("report");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("pij-observer-reinstall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let installed = dir.join("pij-rs");
        let test_binary = std::env::current_exe().expect("test binary");
        // Copied by `cp`, never through a write handle in this process, which
        // a concurrent fork could carry into the exec below (ETXTBSY).
        let copy = |to: &Path| {
            assert!(
                Command::new("cp")
                    .arg(&test_binary)
                    .arg(to)
                    .status()
                    .expect("cp")
                    .success()
            );
        };
        copy(&installed);
        let mut running = Command::new(&installed)
            .args([NAME, "--exact"])
            .env(CHILD, &dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("run the installed copy");
        let fresh = dir.join(".pij-rs.new");
        copy(&fresh);
        std::fs::rename(&fresh, &installed).expect("rename the new copy into place");
        std::fs::write(dir.join("reinstalled"), "").expect("signal");
        assert!(running.wait().expect("the running copy exits").success());

        let report =
            std::fs::read_to_string(dir.join("report")).expect("the running copy reported");
        let lines = report.lines().collect::<Vec<_>>();
        let [current, usable, ran] = lines[..] else {
            panic!("{report}");
        };
        if cfg!(target_os = "linux") {
            assert!(
                current.ends_with(" (deleted)"),
                "the precondition: {current}"
            );
            assert!(
                Command::new(current).arg("--list").output().is_err(),
                "the raw path can't be executed: {current}"
            );
        }
        assert_eq!(
            Path::new(usable).canonicalize().expect("usable path"),
            installed.canonicalize().expect("installed path")
        );
        assert_eq!(ran, "true", "the observer path executes: {report}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
