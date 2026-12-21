use std::env;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::Context;

use maki_agent::command::{self, CustomCommand};
use maki_agent::tools::ToolRegistry;
use maki_config::project::{self, ProjectDecision, TrustMode};
use maki_config::{
    Config, ProjectConfig, RawConfig, install_context_ceiling, load_env_files, load_permissions,
};
use maki_lua::{Interaction, PackPlan, PackReport, PluginHost};
use maki_providers::model::Model;
use maki_storage::StateDir;
use maki_ui::{OpenSession, RunOutcome};

use crate::cli::Cli;
use crate::provider_scripts;
use crate::resume::{self, Resolved};
use crate::setup;

const FALLBACK_MODEL_SPEC: &str = "anthropic/claude-sonnet-4-20250514";
const CONFIG_FALLBACK_WARNING: &str = "config reload failed, using previous config";
const MODEL_FALLBACK_WARNING: &str = "model resolution failed, keeping previous model";
const POLICY_GRANT_NOTICE: &str = "folder trusted by trust.paths pattern";

/// One generation of the app: everything torn down and rebuilt on `/reload`.
/// Dropping it joins the Lua thread via `PluginHost::drop`.
struct Stack {
    plugin_host: PluginHost,
    config: Config,
    commands: Vec<CustomCommand>,
    model: Model,
    needs_login: bool,
}

impl Stack {
    fn timeouts(&self) -> maki_providers::Timeouts {
        maki_providers::Timeouts::from(&self.config.provider)
    }
}

/// Background teardown of the previous generation. `defer` keeps the slow
/// drop (a Lua thread join, capped at 2s in `PluginHost::drop`) off the
/// `/reload` hot path. Joining on replace and on drop covers every exit
/// path, including `?` unwinds, so no VM is abandoned mid-shutdown and at
/// most one teardown is ever in flight.
#[derive(Default)]
struct Teardown(Option<JoinHandle<()>>);

impl Teardown {
    fn defer(&mut self, work: impl FnOnce() + Send + 'static) {
        self.join();
        self.0 = Some(thread::spawn(work));
    }

    fn join(&mut self) {
        if let Some(handle) = self.0.take()
            && handle.join().is_err()
        {
            tracing::warn!("background teardown panicked");
        }
    }
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.join();
    }
}

fn discover_commands(disable: bool, cwd: &Path) -> Vec<CustomCommand> {
    if disable {
        return Vec::new();
    }
    command::discover_commands(cwd)
}

fn config_from(
    raw: RawConfig,
    project_config: &ProjectConfig,
    names: &[String],
    cli: &Cli,
) -> Result<Config> {
    let mut config = raw.into_config(names).context("invalid config")?;
    config.permissions = load_permissions(project_config);

    if cli.yolo || config.always_yolo {
        config.permissions.yolo = true;
    }
    cli.apply_tool_flags(&mut config.agent)?;
    // A turn cap would cut an interactive session short, so
    // `Cli::check_run_path_flags` already refused it outside `-p` and SDK mode.
    config.agent.max_turns = cli.max_turns;
    config.agent.max_budget_usd = cli.max_budget_usd;
    config.validate()?;
    install_context_ceiling(config.context_window);
    Ok(config)
}

fn config_or_fallback(
    loaded: Result<Config>,
    fallback: Option<&Config>,
    warnings: &mut Vec<String>,
) -> Result<Config> {
    match (loaded, fallback) {
        (Ok(config), _) => Ok(config),
        (Err(e), Some(last_good)) => {
            warnings.push(format!("{CONFIG_FALLBACK_WARNING}: {e:#}"));
            Ok(last_good.clone())
        }
        (Err(e), None) => Err(e),
    }
}
/// What every generation is built from, unchanged for the life of the process.
struct Launch<'a> {
    cli: &'a Cli,
    cwd: &'a Path,
    storage: &'a StateDir,
    interaction: Interaction,
}

/// One boot: the generation, its startup warnings, and the trust decision the
/// boot read. A `trust.paths` grant inside it answers that decision, and `grant`
/// names the pattern that did, for the notice the UI shows.
struct Boot {
    stack: Stack,
    warnings: Vec<String>,
    trust: ProjectDecision,
    grant: Option<String>,
}

/// The one construction path for a generation: first startup passes
/// `fallback: None` (fail-fast); `/reload` passes the last-good config and
/// model so a broken config reopens the UI with a warning instead of exiting.
async fn build_stack(
    launch: &Launch<'_>,
    trust: ProjectDecision,
    fallback: Option<(Config, Model)>,
    policy: setup::PolicyGrant,
) -> Result<Boot> {
    let cli = launch.cli;
    let mut plugin_host = setup::start_host(launch.interaction, !cli.no_jit)?;

    let (fallback_config, fallback_model) = fallback.unzip();
    // The grant hands the decision back as a new value, so it moves in and out
    // of the one-shot `build_config` closure through an `Option`.
    let mut trust = Some(trust);
    let mut grant = None;
    let (mut config, mut warnings) = super::load_plugins(
        &mut plugin_host,
        cli.no_plugins,
        if fallback_model.is_some() {
            super::BuiltinFailure::Warn
        } else {
            super::BuiltinFailure::Fatal
        },
        launch.interaction,
        |host, names, warnings| {
            let fallback = fallback_config.as_ref();
            let (config, answered, pattern) = setup::config_before_plugins(
                host,
                trust.take().expect(setup::CONFIG_READ_ONCE),
                launch.storage,
                cli.no_plugins,
                policy,
                names,
                warnings,
                |project_config, raw, names, warnings| {
                    config_or_fallback(
                        config_from(raw, project_config, names, cli),
                        fallback,
                        warnings,
                    )
                },
            )?;
            trust = Some(answered);
            grant = pattern;
            Ok(config)
        },
    )
    .await?;
    let trust = trust.expect(setup::CONFIG_READ_ONCE);

    let commands = discover_commands(cli.no_commands, launch.cwd);

    setup::remember_thinking(&mut config.session_defaults, launch.storage);
    let model_result =
        setup::resolve_model(cli.model.as_deref(), &config.provider, launch.storage).await;
    let (model, needs_login) = match (model_result, fallback_model) {
        (Ok((m, warning)), _) => {
            warnings.extend(warning);
            (m, false)
        }
        (Err(e), Some(last_model)) => {
            warnings.push(format!("{MODEL_FALLBACK_WARNING}: {e:#}"));
            (last_model, false)
        }
        (Err(_), None) if !cli.print => {
            let placeholder = Model::from_spec(FALLBACK_MODEL_SPEC).expect("fallback model");
            (placeholder, true)
        }
        (Err(e), None) => return Err(e),
    };

    Ok(Boot {
        stack: Stack {
            plugin_host,
            config,
            commands,
            model,
            needs_login,
        },
        warnings: super::sanitize_warnings(&warnings),
        trust,
        grant,
    })
}

/// The tab a run opens on. Which session that is lives in [`crate::resume`],
/// and the only step left here is the TUI-only one: an explicit `--model` is a
/// choice about the session being opened, and a session's own spec is what
/// every later switch reads.
fn open_tab(resolved: Resolved, model: &str, explicit_model: bool, cwd: &str) -> OpenSession {
    let mut tab = resolved.into_session(model, cwd);
    if explicit_model {
        tab.session.set_model(model.to_owned());
    }
    tab
}

fn read_initial_prompt(cli_prompt: Option<String>) -> Result<Option<String>> {
    match cli_prompt {
        Some(p) => Ok(Some(p)),
        None if !io::stdin().is_terminal() => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf).context("read stdin")?;
            Ok(Some(buf))
        }
        None => Ok(None),
    }
}

/// A project `.env` is loaded exactly once, when a folder that was not trusted
/// becomes trusted. Every other rebuild must leave the process env alone.
fn should_load_project_env(was_trusted: bool, now_trusted: bool) -> bool {
    !was_trusted && now_trusted
}

/// Replaces a generation's stack. The env load order is the whole safety
/// argument: the old plugin host's thread must be joined before
/// `load_env_files` touches the process env, and the env must be in place
/// before the new host reads config.
///
/// A rebuild never answers the `trust.paths` policy: startup is what does, and
/// an env load here may not run beside a host that is still tearing down.
async fn rebuild(
    launch: &Launch<'_>,
    mut stack: Stack,
    teardown: &mut Teardown,
    trust: ProjectDecision,
    was_trusted: bool,
    pack: Option<PackPlan>,
    fallback: Option<(Config, Model)>,
) -> Result<(Boot, Option<PackReport>)> {
    // Shut the old host down first so nothing can repopulate the registry after
    // the clear: its senders disconnect, the watchdog aborts in-flight
    // callbacks, and only this thread issues loads.
    stack.plugin_host.begin_shutdown();
    ToolRegistry::global().clear_lua();

    let load_env = should_load_project_env(was_trusted, trust.project_config.is_trusted());
    // A package plan has to wait for the old revision leases to close, and an
    // env load may not run beside a thread that can read the env; an ordinary
    // reload does neither and drops the stack in the background.
    if pack.is_some() || load_env {
        teardown.join();
        drop(stack);
    } else {
        teardown.defer(move || drop(stack));
    }
    let pack_report = match pack {
        Some(plan) => Some(maki_lua::apply_pack_plan(plan).await),
        None => None,
    };

    if load_env {
        // This calls `std::env::set_var`. The join above is what keeps it off a
        // thread that may read the env: tokio's worker threads and any telemetry
        // exporter may still be parked, but no host is left that loads config.
        load_env_files(&trust.project_config);
    }

    let boot = build_stack(launch, trust, fallback, setup::PolicyGrant::Skip).await?;
    Ok((boot, pack_report))
}

pub async fn run(mut cli: Cli, mut legacy_notice: Option<String>) -> Result<()> {
    let storage = StateDir::resolve().context("resolve data directory")?;
    maki_providers::model_registry::load(&storage);

    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());

    // Only the interactive UI can answer an install confirmation or a trust
    // prompt. The other modes refuse the install with its reason and skip
    // untrusted project config with a warning, terminal or not.
    let headless = cli.print || cli.is_sdk_mode();
    let interaction = if headless {
        Interaction::None
    } else {
        Interaction::Tty
    };
    // `--trust` answers the question up front, so it holds wherever Maki runs.
    // Without it the store is the only source of an answer this early.
    let mode = if cli.trust {
        TrustMode::Session
    } else {
        TrustMode::Consult
    };
    let trust = project::resolve(&storage, &cwd, mode);
    load_env_files(&trust.project_config);
    let mut teardown = Teardown::default();
    let launch = Launch {
        cli: &cli,
        cwd: &cwd,
        storage: &storage,
        interaction,
    };
    // The `trust.paths` policy is answered from this read, so a folder it grants
    // boots its host once with the trusted config instead of twice.
    let Boot {
        mut stack,
        warnings: mut startup_warnings,
        mut trust,
        grant,
    } = build_stack(&launch, trust, None, setup::PolicyGrant::Apply).await?;

    // The card owns the terminal, so it is drawn before logging, telemetry and
    // the panic hook claim it, and while the process is still single-threaded.
    // Every mode settles the question here, so a policy grant reaches `-p` and
    // the SDK exactly as it reaches the UI; only the card is TUI-only.
    let can_ask = !headless && io::stdin().is_terminal() && io::stderr().is_terminal();
    // Declared before the early returns so a policy grant can name its pattern
    // in the UI's first frame. A headless run returns before the UI exists and
    // drops it; its grant is already visible through `maki trust list`.
    let mut notice = grant.map(|pattern| format!("{POLICY_GRANT_NOTICE} {pattern}"));
    // A match is an answer given in advance, so it leaves nothing to ask. The
    // card is the one answer that can only be given here, which is why it still
    // rebuilds: unlike the policy, it is not known before the run starts.
    if notice.is_none() {
        let answer = trust
            .state
            .unanswered()
            // `prompt = false` silences the card only.
            .filter(|_| can_ask && stack.config.trust.prompt)
            .map(maki_ui::ask_trust);
        match answer {
            Some(answer) => {
                let was_trusted = trust.project_config.is_trusted();
                trust = project::apply_answer(&storage, trust, answer);
                if should_load_project_env(was_trusted, trust.project_config.is_trusted()) {
                    // The untrusted build's warnings describe a config this run
                    // no longer uses, and `build_stack` reports `trust.warning`.
                    let (boot, _) = rebuild(
                        &launch,
                        stack,
                        &mut teardown,
                        trust,
                        was_trusted,
                        None,
                        None,
                    )
                    .await?;
                    stack = boot.stack;
                    startup_warnings = boot.warnings;
                    trust = boot.trust;
                } else {
                    startup_warnings.extend(trust.warning.clone());
                }
            }
            // A run that cannot ask says so instead of silently dropping the files.
            None => startup_warnings.extend(trust.state.restricted_warning()),
        }
    }

    setup::init_logging(&stack.config.storage, trust.project_config.config_root());
    setup::init_telemetry(&stack.config.telemetry);
    setup::install_panic_log_hook();
    setup::warn_ignored_provider_fields();

    // Discovery runs before logging is initialized, so a package problem has
    // no log to reach either. The TUI shows these in its first generation; a
    // mode that never opens the UI has to report them here or a broken
    // package fails in complete silence.
    if cli.is_sdk_mode() || cli.print {
        for warning in startup_warnings
            .iter()
            .chain(&provider_scripts::startup_warning())
        {
            eprintln!("warning: {warning}");
        }
    }

    // Resolved before the modes diverge, so `--print`, the SDK and the UI
    // cannot pick different sessions, different ids or a different cwd to look
    // in, and all three report the same start to telemetry.
    let cwd_str = cwd.to_string_lossy().into_owned();
    let resolved = resume::resolve(&cli, &cwd_str, &storage)?;
    setup::report_session_start(resolved.start_type, Some(&resolved.id));

    if cli.is_sdk_mode() {
        let prompt_slots = stack
            .plugin_host
            .event_handle()
            .collect_prompt_slots(Some(resolved.id.as_str()))
            .await;
        let (resumed, claim) = resolved.into_resumed();
        let timeouts = stack.timeouts();
        let interrupt = crate::sdk_mode::run(crate::sdk_mode::SdkParams {
            cli,
            resumed,
            claim,
            model: stack.model,
            config: stack.config.agent,
            permissions_config: stack.config.permissions,
            timeouts,
            prompt_slots,
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            lua_handle: stack.plugin_host.event_handle(),
            project_config: trust.project_config.clone(),
        })
        .await
        .context("run sdk mode")?;
        drop(stack.plugin_host);
        teardown.join();
        interrupt.exit_if_caught();
        return Ok(());
    }

    if cli.print {
        let (resumed, claim) = resolved.into_resumed();
        let timeouts = stack.timeouts();
        let background_wait = cli.background_wait();
        let host_prompt = cli.host_prompt();
        let (interrupt, code) = crate::print::run(crate::print::PrintParams {
            model: stack.model,
            prompt: cli.initial_prompt,
            image_paths: cli.images,
            format: cli.output_format,
            verbose: cli.verbose,
            config: stack.config.agent,
            permissions_config: stack.config.permissions,
            timeouts,
            lua_handle: stack.plugin_host.event_handle(),
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            project_config: trust.project_config.clone(),
            host_prompt,
            resumed,
            claim,
            background_wait,
        })
        .await
        .context("run print mode")?;
        drop(stack.plugin_host);
        teardown.join();
        interrupt.exit_if_caught();
        if code != 0 {
            maki_otel::shutdown(crate::TELEMETRY_SHUTDOWN_TIMEOUT);
            std::process::exit(code);
        }
        return Ok(());
    }

    let mut tabs = vec![open_tab(
        resolved,
        &stack.model.spec(),
        cli.model.is_some(),
        &cwd_str,
    )];
    let mut focused = 0;
    let mut handed_over = Vec::new();
    let mut warnings = startup_warnings;
    let mut initial_prompt = read_initial_prompt(cli.initial_prompt.take())?;
    let launch = Launch {
        cli: &cli,
        cwd: &cwd,
        storage: &storage,
        interaction,
    };

    loop {
        for OpenSession { session, .. } in &mut tabs {
            if session.messages().is_empty() {
                stack.config.session_defaults.seed(&mut session.meta);
            }
        }

        let outcome = maki_ui::run(
            maki_ui::EventLoopParams {
                // The startup default only (`--model`, then last-used, then
                // config). It seeds `ModelSlots` and catches a session whose
                // model will not resolve. Otherwise each tab runs on its own
                // recorded spec.
                model: stack.model.clone(),
                needs_login: stack.needs_login,
                commands: std::mem::take(&mut stack.commands),
                sessions: std::mem::take(&mut tabs),
                focused,
                startup_warnings: std::mem::take(&mut warnings),
                startup_notice: notice.take(),
                // The scripts are read per run: plugins have just (re)loaded,
                // and a script one of them now replaces is no longer worth a
                // word. An alert, not a status-bar flash: both say where the
                // user's files are, and a 1.5s flash is too short to read.
                startup_alert: [legacy_notice.take(), provider_scripts::startup_warning()]
                    .into_iter()
                    .flatten()
                    .reduce(|shown, next| format!("{shown}\n\n{next}")),
                storage: storage.clone(),
                config: stack.config.agent.clone(),
                ui_config: stack.config.ui.clone(),
                input_history_size: stack.config.storage.input_history_size,
                max_log_bytes: stack.config.storage.max_log_bytes,
                permissions: Arc::new(maki_agent::permissions::PermissionManager::new(
                    stack.config.permissions.clone(),
                    cwd.clone(),
                    trust.project_config.clone(),
                    stack.plugin_host.plugin_rules(),
                )),
                timeouts: stack.timeouts(),
                exit_on_done: cli.exit_on_done,
                background_wait: cli.background_wait(),
                lua_command_reader: stack.plugin_host.command_reader(),
                keymap_reader: stack.plugin_host.keymap_reader(),
                hint_reader: stack.plugin_host.hint_reader(),
                input_rules_reader: stack.plugin_host.input_rules_reader(),
                ui_action_rx: stack
                    .plugin_host
                    .take_ui_action_rx()
                    .expect("the UI takes the plugin action queue once"),
                ui_waker: stack.plugin_host.ui_waker(),
                lua_event_handle: stack.plugin_host.event_handle(),
                model_policy: Arc::new(stack.config.provider.model_policy.clone()),
                project_config: trust.project_config.clone(),
                trust: trust.state.clone(),
                handed_over: std::mem::take(&mut handed_over),
                host_prompt: cli.host_prompt(),
            },
            initial_prompt.take(),
        )
        .await
        .context("run UI")?;

        match outcome {
            RunOutcome::Exit { session_id, code } => {
                if let Some(session_id) = session_id {
                    let argv0 = env::args_os().next().unwrap_or_default();
                    eprintln!(
                        "Resume session:\n\n  {} -r {session_id}",
                        argv0.to_string_lossy()
                    );
                }
                let started = Instant::now();
                drop(stack);
                let stack_ms = started.elapsed().as_millis() as u64;
                teardown.join();
                tracing::info!(
                    stack_ms,
                    teardown_ms = started.elapsed().as_millis() as u64 - stack_ms,
                    "plugin host and teardown joined"
                );
                if code != 0 {
                    maki_otel::shutdown(crate::TELEMETRY_SHUTDOWN_TIMEOUT);
                    std::process::exit(code);
                }
                return Ok(());
            }
            RunOutcome::Reload {
                tabs: reloaded,
                focused: f,
                pack,
                mailboxes,
            } => {
                // Held across the rebuild: a result no run drained yet lives
                // only there.
                handed_over = mailboxes;
                let started = Instant::now();
                let last_good = (stack.config.clone(), stack.model.clone());
                let was_trusted = trust.project_config.is_trusted();
                // Re-read the store: a `/trust` grant, or a `maki trust add`
                // run in another terminal, only takes effect from here.
                trust = project::resolve(&storage, &cwd, mode);
                let (boot, pack_report) = rebuild(
                    &launch,
                    stack,
                    &mut teardown,
                    trust,
                    was_trusted,
                    pack,
                    Some(last_good),
                )
                .await?;
                let Boot {
                    stack: new_stack,
                    warnings: new_warnings,
                    trust: new_trust,
                    ..
                } = boot;
                trust = new_trust;
                tabs = reloaded;
                if tabs.is_empty() {
                    let replacement = Resolved::fresh(&storage);
                    setup::report_session_start(replacement.start_type, Some(&replacement.id));
                    tabs.push(replacement.into_session(&new_stack.model.spec(), &cwd_str));
                }
                stack = new_stack;
                if let Some(report) = pack_report {
                    notice = report.changed().then(|| report.summary());
                    warnings = super::sanitize_warnings(&report.failures);
                }
                warnings.extend(new_warnings);
                focused = f.min(tabs.len() - 1);
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    tabs = tabs.len(),
                    "reload: rebuilt plugins and config"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use color_eyre::eyre::eyre;
    use maki_config::project::policy_grant;
    use maki_providers::Message;
    use maki_storage::paths::canonicalize_clean;
    use maki_storage::sessions::SessionClaim;
    use maki_ui::AppSession;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::{TempDir, tempdir};
    use test_case::test_case;

    const STARTUP_SPEC: &str = "anthropic/claude-sonnet-4-5";
    const STORED_SPEC: &str = "zai/glm-4.6";
    const CWD: &str = "/project";
    const STORED_MESSAGE: &str = "the turn the stored session already had";
    const BROKEN_INIT: &str = "error('broken init lua must not run')";
    const FAST_PROJECT_INIT: &str = "maki.setup({ always_fast = true })";
    const GRANT_ENV: &str = "MAKI_TEST_TRUST_PATHS_ENV";
    const KEEP_KEYMAP: &str = "maki.keymap.set('n', '<F5>', function() end, { unique = true })";
    const DECLARED_PACKAGE: &str = "declared-demo";
    const PROBE_TOOL: &str = "declared_demo_probe";
    const PROBE_TOOL_LUA: &str = r#"maki.api.register_tool({
  name = "__TOOL__",
  kind = "read",
  description = "Reports that its package loaded.",
  schema = { type = "object", properties = {} },
  handler = function() return "loaded" end,
})"#;
    const NOT_ENABLED: &str = "a package init.lua declares must be enabled in the booted config";
    const NOT_LOADED: &str = "an enabled package must load, so its tool is registered";

    /// The package names of a boot that declares none.
    fn no_packages(_: &PluginHost) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Writes the global `init.lua` into a config dir this test owns. It is the
    /// only place `trust.paths` may come from, and the base directories are
    /// resolved once per process, so this runs before anything reads them.
    fn global_init_lua(source: &str) -> TempDir {
        let home = tempdir().expect("tempdir");
        let config_home = home.path().join("config");
        fs::create_dir_all(&config_home).expect("mkdir config home");
        // SAFETY: nextest runs every test in its own process, and nothing has
        // read the base directories yet.
        unsafe {
            env::set_var("HOME", home.path());
            env::set_var("XDG_CONFIG_HOME", &config_home);
            env::set_var("APPDATA", &config_home);
        }
        let global = maki_storage::paths::config_dir().expect("config dir");
        assert!(
            global.starts_with(home.path()),
            "the test must own the global config dir, got {global:?}"
        );
        fs::write(global.join("init.lua"), source).expect("write global init.lua");
        home
    }

    /// A project directory with gated files, and the trust decision a run reads
    /// for it before it has answered anything.
    fn unanswered_project(cwd: &Path) -> (StateDir, ProjectDecision) {
        fs::create_dir_all(cwd.join(".maki")).expect("mkdir .maki");
        fs::write(cwd.join(".maki/init.lua"), FAST_PROJECT_INIT).expect("write project init.lua");
        let storage = StateDir::from_path(cwd.join(".state"));
        let trust = project::resolve(&storage, cwd, TrustMode::Consult);
        (storage, trust)
    }

    /// The policy lives in the config it gates, so that config is read before
    /// any plugin loads: a match answers the question, loads the project env and
    /// re-reads the config with the trusted project files on the host that is
    /// already up, instead of tearing that host down and booting the stack
    /// again.
    #[tokio::test]
    async fn a_trust_paths_match_boots_one_host_with_the_project_config() {
        let dir = tempdir().expect("tempdir");
        let project_dir = dir.path().join("project");
        fs::create_dir_all(&project_dir).expect("mkdir project");
        let cwd = canonicalize_clean(&project_dir);
        let pattern = cwd.to_str().expect("UTF-8 project path").replace('\\', "/");
        let _home = global_init_lua(&format!(
            "maki.setup({{ trust = {{ paths = {{ {pattern:?} }} }} }})\n{KEEP_KEYMAP}"
        ));
        let (storage, trust) = unanswered_project(&cwd);
        fs::write(cwd.join(".maki/.env"), format!("{GRANT_ENV}=loaded\n")).expect("write .env");
        assert!(
            trust.state.unanswered().is_some(),
            "the policy needs an unanswered folder"
        );

        let cli = Cli::parse_from(["maki"]);
        let launch = Launch {
            cli: &cli,
            cwd: &cwd,
            storage: &storage,
            interaction: Interaction::None,
        };
        let boots = setup::host_boots();
        let Boot {
            stack,
            trust,
            grant,
            ..
        } = build_stack(&launch, trust, None, setup::PolicyGrant::Apply)
            .await
            .expect("boot");

        assert_eq!(
            setup::host_boots(),
            boots + 1,
            "a granted folder boots one host"
        );
        assert_eq!(
            grant.as_deref(),
            Some(pattern.as_str()),
            "the notice names the pattern that matched"
        );
        assert!(trust.project_config.is_trusted());
        assert!(
            stack.config.session_defaults.fast,
            "the project init.lua the grant unlocked must be in the config"
        );
        assert_eq!(
            env::var(GRANT_ENV).as_deref(),
            Ok("loaded"),
            "the project env must be loaded before the trusted read"
        );
        assert!(
            policy_grant(&trust.state, &stack.config.trust).is_none(),
            "startup cannot answer the policy twice"
        );
    }

    /// A folder no pattern matches keeps the old path: one boot, the project
    /// files skipped, and the card still the one that can answer.
    #[tokio::test]
    async fn an_unmatched_folder_boots_one_host_and_stays_untrusted() {
        let dir = tempdir().expect("tempdir");
        let project_dir = dir.path().join("project");
        fs::create_dir_all(&project_dir).expect("mkdir project");
        let cwd = project_dir.canonicalize().expect("canonical project");
        let _home = global_init_lua(&format!(
            "maki.setup({{ trust = {{ paths = {{ {:?} }} }} }})",
            cwd.join("elsewhere")
        ));
        let (storage, trust) = unanswered_project(&cwd);

        let cli = Cli::parse_from(["maki"]);
        let launch = Launch {
            cli: &cli,
            cwd: &cwd,
            storage: &storage,
            interaction: Interaction::None,
        };
        let boots = setup::host_boots();
        let Boot {
            stack,
            trust,
            grant,
            ..
        } = build_stack(&launch, trust, None, setup::PolicyGrant::Apply)
            .await
            .expect("boot");

        assert_eq!(setup::host_boots(), boots + 1);
        assert!(grant.is_none(), "no pattern may match this folder");
        assert!(!trust.project_config.is_trusted());
        assert!(
            !stack.config.session_defaults.fast,
            "the untrusted project init.lua must not run"
        );
        assert!(
            trust.state.unanswered().is_some() && stack.config.trust.prompt,
            "the card is still the one that can answer"
        );
    }

    /// A git repository on disk that `maki.pack.add` installs without the
    /// network, whose only plugin registers a tool a boot can look for.
    fn local_package(dir: &TempDir) -> PathBuf {
        let origin = dir.path().join("origin");
        fs::create_dir_all(origin.join("plugin")).expect("mkdir package");
        fs::write(
            origin.join("plugin").join("init.lua"),
            PROBE_TOOL_LUA.replace("__TOOL__", PROBE_TOOL),
        )
        .expect("write package init.lua");
        let steps: [&[&str]; 5] = [
            &["init", "--quiet"],
            &["config", "user.email", "maki@example.com"],
            &["config", "user.name", "maki test"],
            &["add", "."],
            &["commit", "--quiet", "-m", "probe"],
        ];
        for args in steps {
            let status = Command::new("git")
                .args(args)
                .current_dir(&origin)
                .status()
                .expect("run git");
            assert!(status.success(), "git {} failed", args.join(" "));
        }
        origin
    }

    /// A package `init.lua` declares with `maki.pack.add` is known only once
    /// the init files have run. The config read resolved the names first, so
    /// the package was installed, left out of `plugins.packages` and never
    /// loaded, with nothing said: its provider was missing from `/model` in
    /// every mode but the one-shot subcommands, which read after the init files.
    #[tokio::test]
    async fn a_package_declared_in_init_lua_loads_in_the_booted_stack() {
        let dir = tempdir().expect("tempdir");
        let origin = local_package(&dir);
        let _home = global_init_lua(&format!(
            "maki.pack.add({{ {{ src = {:?}, name = {DECLARED_PACKAGE:?} }} }}, {{ confirm = false }})",
            origin.display().to_string(),
        ));
        let project_dir = dir.path().join("project");
        fs::create_dir_all(&project_dir).expect("mkdir project");
        let cwd = canonicalize_clean(&project_dir);
        let storage = StateDir::from_path(cwd.join(".state"));
        let cli = Cli::parse_from(["maki"]);
        let launch = Launch {
            cli: &cli,
            cwd: &cwd,
            storage: &storage,
            interaction: Interaction::None,
        };

        let Boot {
            stack, warnings, ..
        } = build_stack(
            &launch,
            project::resolve(&storage, &cwd, TrustMode::Consult),
            None,
            setup::PolicyGrant::Apply,
        )
        .await
        .expect("boot");

        assert!(
            stack
                .config
                .plugins
                .packages
                .contains(&DECLARED_PACKAGE.to_owned()),
            "{NOT_ENABLED}: {:?}",
            stack.config.plugins.packages
        );
        assert!(
            ToolRegistry::global().get(PROBE_TOOL).is_some(),
            "{NOT_LOADED}: {warnings:?}"
        );
    }

    #[test_case(false, false, false ; "untrusted reload leaves the env alone")]
    #[test_case(true, true, false ; "ordinary reload of a trusted folder does not reload the env")]
    #[test_case(true, false, false ; "a revoked folder does not reload the env")]
    #[test_case(false, true, true ; "a fresh grant loads the project env")]
    fn project_env_loads_only_on_the_grant(was_trusted: bool, now_trusted: bool, expected: bool) {
        assert_eq!(should_load_project_env(was_trusted, now_trusted), expected);
    }

    /// `second_saw_first` requires both joins: `defer` joining the first
    /// closure before spawning the second, and `Drop` joining the second
    /// before the assert reads the flag.
    #[test]
    fn teardown_defer_joins_previous_and_drop_joins_last() {
        let first_done = Arc::new(AtomicBool::new(false));
        let second_saw_first = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();

        let set = Arc::clone(&first_done);
        teardown.defer(move || set.store(true, Ordering::Release));

        let read = Arc::clone(&first_done);
        let record = Arc::clone(&second_saw_first);
        teardown.defer(move || record.store(read.load(Ordering::Acquire), Ordering::Release));

        drop(teardown);
        assert!(second_saw_first.load(Ordering::Acquire));
    }

    #[test]
    fn teardown_swallows_panic_and_keeps_working() {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        let after_panic_ran = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();
        teardown.defer(|| panic!("intentional"));
        let set = Arc::clone(&after_panic_ran);
        teardown.defer(move || set.store(true, Ordering::Release));
        drop(teardown);

        std::panic::set_hook(prev_hook);
        assert!(after_panic_ran.load(Ordering::Acquire));
    }

    fn test_config() -> Config {
        RawConfig::default()
            .into_config(&[])
            .expect("default config")
    }

    #[test]
    fn broken_config_with_fallback_uses_last_good_and_warns() {
        let mut last_good = test_config();
        last_good.session_defaults.fast = true;
        let mut warnings = Vec::new();

        let config = config_or_fallback(Err(eyre!("boom")), Some(&last_good), &mut warnings)
            .expect("fallback config");

        assert!(config.session_defaults.fast);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].starts_with(CONFIG_FALLBACK_WARNING),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("boom"), "{warnings:?}");
    }

    #[test]
    fn broken_config_without_fallback_is_fatal() {
        let mut warnings = Vec::new();
        let err = match config_or_fallback(Err(eyre!("boom")), None, &mut warnings) {
            Err(e) => e,
            Ok(_) => panic!("expected error without fallback"),
        };
        assert!(err.to_string().contains("boom"));
        assert!(warnings.is_empty());
    }

    /// `--no-plugins` keeps the Lua host live (tools + default keymap
    /// still load) but skips user `init.lua`, so a broken project
    /// `init.lua` must not be executed in that mode.
    #[test]
    fn no_plugins_skips_broken_init_lua_but_keeps_host_alive() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join(".maki")).expect("mkdir .maki");
        fs::write(dir.path().join(".maki/init.lua"), BROKEN_INIT).expect("write init.lua");

        let cli = Cli::parse_from(["maki", "--no-plugins"]);
        assert!(cli.no_plugins);

        let mut plugin_host =
            setup::start_host(Interaction::None, true).expect("live host boots under --no-plugins");
        let storage = StateDir::from_path(dir.path().join("state"));
        let trust = project::resolve_noninteractive(dir.path(), TrustMode::Session);

        let (config, trust, grant) = setup::config_before_plugins(
            &plugin_host,
            trust,
            &storage,
            cli.no_plugins,
            setup::PolicyGrant::Skip,
            &no_packages,
            &mut Vec::new(),
            |project_config, raw, names, _| config_from(raw, project_config, names, &cli),
        )
        .expect("no-plugins must skip the broken init.lua and still load defaults");
        assert!(
            !config.plugins.names.is_empty(),
            "default builtin plugins must still be enabled under --no-plugins"
        );
        assert!(trust.project_config.is_trusted());
        assert!(grant.is_none());

        plugin_host
            .load_builtins(&config.plugins)
            .expect("builtins load on the live host under --no-plugins");

        plugin_host.begin_shutdown();
    }

    /// Negative control for the test above: without `--no-plugins`, the
    /// same broken `init.lua` must surface as an error so the skip path
    /// cannot silently regress into a tautology.
    #[test]
    fn broken_init_lua_errors_without_no_plugins() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join(".maki")).expect("mkdir .maki");
        fs::write(dir.path().join(".maki/init.lua"), BROKEN_INIT).expect("write init.lua");

        let cli = Cli::parse_from(["maki"]);
        assert!(!cli.no_plugins);

        let mut plugin_host = setup::start_host(Interaction::None, true).expect("live host boots");
        let storage = StateDir::from_path(dir.path().join("state"));
        let trust = project::resolve_noninteractive(dir.path(), TrustMode::Session);

        let config = setup::config_before_plugins(
            &plugin_host,
            trust,
            &storage,
            cli.no_plugins,
            setup::PolicyGrant::Skip,
            &no_packages,
            &mut Vec::new(),
            |project_config, raw, names, _| config_from(raw, project_config, names, &cli),
        );
        assert!(
            config.is_err(),
            "broken init.lua must error without --no-plugins"
        );

        plugin_host.begin_shutdown();
    }

    /// A session's recorded spec is the single source of truth for the model
    /// its tab runs on, so both directions matter. An explicit `--model` used
    /// to be ignored on a resumed session, and without one the startup default
    /// must not overwrite the recorded spec, or per tab models die on every
    /// restart.
    #[test_case(false, STORED_SPEC ; "a resumed tab keeps its own spec")]
    #[test_case(true, STARTUP_SPEC ; "explicit model wins over a resumed spec")]
    fn explicit_model_overrides_only_a_resumed_spec(explicit_model: bool, expected_spec: &str) {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let cwd = dir.path().to_string_lossy().into_owned();
        let mut stored = AppSession::new(STORED_SPEC, &cwd);
        stored.push_message(Message::user(STORED_MESSAGE.to_owned()));
        let stored_id = stored.id;
        stored
            .save(
                &SessionClaim::acquire(stored_id, &storage).expect("claim"),
                &storage,
            )
            .expect("write session to disk");
        let resolved = resume::resolve(&Cli::parse_from(["maki", "-c"]), &cwd, &storage)
            .expect("continue resolves");

        let session = open_tab(resolved, STARTUP_SPEC, explicit_model, &cwd).session;

        assert_eq!(session.id, stored_id);
        assert_eq!(
            session
                .messages()
                .iter()
                .filter_map(|m| m.user_text())
                .collect::<Vec<_>>(),
            vec![STORED_MESSAGE]
        );
        assert_eq!(session.model, expected_spec);
    }

    /// A fresh tab opens on the startup spec, which already folded in
    /// `--model`, and under the id the resolver picked, so what the run
    /// reports is what it writes.
    #[test]
    fn a_fresh_tab_opens_on_the_resolved_id_and_the_startup_spec() {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let resolved = Resolved::fresh(&storage);
        let id = resolved.id.id();
        let session = open_tab(resolved, STARTUP_SPEC, false, CWD).session;

        assert_eq!(session.id, id);
        assert!(session.messages().is_empty());
        assert_eq!(session.model, STARTUP_SPEC);
    }
}
