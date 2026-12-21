use std::env;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::Context;

use maki_acp::ProjectStack;
use maki_config::project::{self, ProjectDecision, TrustMode};
use maki_config::{Config, install_context_ceiling, load_env_files};
use maki_lua::{Interaction, PluginHost};
use maki_storage::StateDir;

use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::provider_scripts;
use crate::setup;

/// Every plugin a generation needs, booted once: the config that carries the
/// `trust.paths` policy is read on the host before any plugin loads, so a folder
/// the policy grants never boots a second host to get the trusted config.
async fn load_stack(
    cli: &Cli,
    trust: ProjectDecision,
    storage: &StateDir,
) -> Result<(PluginHost, Config, Vec<String>, ProjectDecision)> {
    let mut plugin_host = setup::start_host(Interaction::None, !cli.no_jit)?;

    // The grant hands the decision back as a new value, so it moves in and out
    // of the one-shot `build_config` closure through an `Option`.
    let mut trust = Some(trust);
    let (config, warnings) = super::load_plugins(
        &mut plugin_host,
        cli.no_plugins,
        super::BuiltinFailure::Fatal,
        Interaction::None,
        |host, names, warnings| {
            let names = names(host)?;
            let (config, answered, _) = setup::config_before_plugins(
                host,
                trust.take().expect(setup::CONFIG_READ_ONCE),
                storage,
                cli.no_plugins,
                setup::PolicyGrant::Apply,
                warnings,
                |_, raw, _| {
                    let mut config = raw.into_config(&names).context("invalid config")?;
                    cli.apply_tool_flags(&mut config.agent)?;
                    config.validate()?;
                    Ok(config)
                },
            )?;
            trust = Some(answered);
            install_context_ceiling(config.context_window);
            Ok(config)
        },
    )
    .await?;
    let trust = trust.expect(setup::CONFIG_READ_ONCE);
    Ok((plugin_host, config, warnings, trust))
}

pub async fn run(
    cli: &Cli,
    model_arg: Option<String>,
    yolo: bool,
    trust_mode: TrustMode,
    legacy_notice: Option<String>,
) -> Result<()> {
    // Taken before any `.env` loads, so a child for another folder never sees this one's.
    let child_env = env::vars_os().collect();
    let relay = env::var_os(maki_acp::RELAYED_ENV).is_none();
    let storage = StateDir::resolve().context("resolve data directory")?;
    maki_providers::model_registry::load(&storage);

    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    let launch_dir = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let trust = project::resolve(&storage, &cwd, trust_mode);
    load_env_files(&trust.project_config);

    let (plugin_host, mut config, mut warnings, trust) = load_stack(cli, trust, &storage).await?;
    warnings.extend(provider_scripts::startup_warning());
    warnings.extend(legacy_notice);
    super::report_warnings(warnings);

    let timeouts = maki_providers::Timeouts::from(&config.provider);

    let (model, warning) =
        setup::resolve_model(model_arg.as_deref(), &config.provider, &storage).await?;
    super::report_warnings(Vec::from_iter(warning));
    setup::remember_thinking(&mut config.session_defaults, &storage);

    setup::init_logging(&config.storage, trust.project_config.config_root());
    setup::init_telemetry(&config.telemetry);
    setup::install_panic_log_hook();
    setup::warn_ignored_provider_fields();

    let prompt_slots = plugin_host.event_handle().collect_prompt_slots(None).await;

    let event_handle = plugin_host.event_handle();
    let interrupt = Interrupt::install();
    maki_acp::run(maki_acp::AcpParams {
        stack: ProjectStack {
            model,
            config: config.agent,
            timeouts,
            prompt_slots: Arc::new(prompt_slots),
            defaults: config.session_defaults,
            model_policy: Arc::new(config.provider.model_policy),
            plugin_rules: plugin_host.plugin_rules(),
            trust_policy: Arc::new(config.trust),
            yolo: yolo || config.always_yolo,
            on_session_end: Some(Arc::new(move |id, reason| {
                let handle = event_handle.clone();
                Box::pin(async move { handle.end_sessions([id], reason).await })
            })),
        },
        launch_dir,
        child_env,
        relay,
        trust_mode,
        storage,
        background: cli.background_wait().is_some(),
        host_prompt: cli.host_prompt(),
        commands: !cli.no_commands,
        stop: interrupt.stop(),
    })
    .await?;
    drop(plugin_host);
    interrupt.exit_if_caught();
    Ok(())
}
