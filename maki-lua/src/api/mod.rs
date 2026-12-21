pub(crate) mod action;
pub(crate) mod agent;
pub(crate) mod r#async;
pub(crate) mod autocmd;
pub(crate) mod base64;
pub(crate) mod card;
pub(crate) mod env;
pub(crate) mod r#fn;
pub(crate) mod fs;
pub(crate) mod image;
pub(crate) mod interpreter;
pub(crate) mod json;
pub(crate) mod keymap;
pub(crate) mod log;
pub(crate) mod model;
pub(crate) mod net;
pub(crate) mod options;
pub(crate) mod output;
pub(crate) mod pack;
pub(crate) mod plan;
pub(crate) mod provider;
pub(crate) mod session;
pub(crate) mod slot;
pub(crate) mod split;
pub(crate) mod task;
pub(crate) mod text;
pub(crate) mod tool;
pub(crate) mod top;
pub(crate) mod treesitter;
pub(crate) mod ui;
pub(crate) mod util;
pub(crate) mod uv;
pub(crate) mod version;
pub(crate) mod yaml;

// --- fork ---
pub(crate) mod browser;
pub(crate) mod computer;
pub(crate) mod lsp;
pub(crate) mod mcp;
pub(crate) mod pwsh;
pub(crate) mod regex;
pub(crate) mod review;

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use mlua::{Lua, Result as LuaResult, Table, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::api::options::PluginOpts;
use crate::api::tool::{PendingRules, PendingTools};
use crate::api::util::command::UiAction;
use crate::plugin_permissions::{
    NetEgress, Permission, PluginPermissions, PluginReach, warn_invalid_net_hosts,
};
use maki_providers::plugin::DeclAuthority;

/// Who a `maki` global belongs to: the name everything it registers is filed
/// under, whether that code shipped inside the binary, and the slugs the trust
/// layer granted this load to register. One value, so a call site cannot hand
/// over the name and forget the authority behind it.
#[derive(Clone)]
pub(crate) struct Owner {
    pub name: Arc<str>,
    pub authority: DeclAuthority,
    pub granted_providers: Arc<[String]>,
}

/// Everything a lazily built namespace needs, none of it holding a `Lua`
/// handle: the builders run during an `__index` call, so capturing VM state
/// here would put its `Drop` inside a Lua callback.
struct GlobalCtx {
    plugin: Arc<str>,
    permissions: PluginPermissions,
    reach: PluginReach,
    owner: Owner,
    egress: NetEgress,
    ui_action_tx: Option<UnboundedSender<UiAction>>,
}

type NamespaceBuilder = fn(&Lua, &GlobalCtx) -> LuaResult<Table>;

/// The one ordered list of top-level namespaces, built on first access.
/// `maki.api` is not here: almost every plugin touches it at load.
const NAMESPACES: &[(&str, NamespaceBuilder)] = &[
    ("env", |lua, ctx| {
        env::create_env_table(lua, &ctx.permissions)
    }),
    ("fs", |lua, ctx| {
        fs::create_fs_table(lua, &ctx.permissions, Arc::clone(&ctx.plugin))
    }),
    ("log", |lua, ctx| {
        log::create_log_table(lua, Arc::clone(&ctx.plugin))
    }),
    ("output", |lua, ctx| {
        output::create_output_table(lua, &ctx.permissions, Arc::clone(&ctx.plugin))
    }),
    ("lsp", |lua, ctx| {
        lsp::create_lsp_table(lua, &ctx.permissions)
    }),
    ("review", |lua, ctx| {
        review::create_review_table(lua, &ctx.permissions)
    }),
    ("treesitter", |lua, ctx| {
        treesitter::create_treesitter_table(lua, &ctx.permissions)
    }),
    ("uv", |lua, ctx| uv::create_uv_table(lua, &ctx.permissions)),
    ("base64", |lua, _| base64::create_base64_table(lua)),
    ("image", |lua, _| image::create_image_table(lua)),
    ("json", |lua, _| json::create_json_table(lua)),
    ("yaml", |lua, _| yaml::create_yaml_table(lua)),
    ("version", |lua, _| version::create_version_table(lua)),
    ("net", |lua, ctx| {
        let net = net::create_net_table(
            lua,
            &ctx.permissions,
            ctx.egress.clone(),
            Arc::clone(&ctx.plugin),
        )?;
        #[cfg(unix)]
        net::unix::add_unix_methods(&net, lua, &ctx.permissions, Arc::clone(&ctx.plugin))?;
        Ok(net)
    }),
    ("plan", |lua, ctx| {
        plan::create_plan_table(lua, ctx.ui_action_tx.clone(), &ctx.permissions)
    }),
    ("provider", |lua, ctx| {
        provider::create_provider_namespace(
            lua,
            &ctx.permissions,
            ctx.owner.clone(),
            ctx.egress.clone(),
            ctx.ui_action_tx.clone(),
        )
    }),
    ("text", |lua, _| text::create_text_table(lua)),
    ("session", |lua, ctx| {
        session::create_session_table(
            lua,
            ctx.ui_action_tx.clone(),
            &ctx.permissions,
            ctx.permissions.clone(),
            Arc::clone(&ctx.plugin),
        )
    }),
    ("model", |lua, ctx| {
        model::create_model_table(lua, ctx.ui_action_tx.clone(), &ctx.permissions)
    }),
    ("task", |lua, ctx| {
        task::create_task_table(lua, ctx.ui_action_tx.clone(), &ctx.permissions)
    }),
    ("mcp", |lua, ctx| {
        mcp::create_mcp_table(lua, ctx.ui_action_tx.clone())
    }),
    ("ui", |lua, ctx| {
        ui::create_ui_table(
            lua,
            ctx.ui_action_tx.clone(),
            Arc::clone(&ctx.plugin),
            ctx.reach.clone(),
        )
    }),
    ("fn", |lua, ctx| {
        r#fn::create_fn_table(
            lua,
            Arc::clone(&ctx.plugin),
            &ctx.permissions,
            ctx.permissions.clone(),
            ctx.ui_action_tx.clone(),
        )
    }),
    ("async", |lua, ctx| {
        r#async::create_async_table(lua, Arc::clone(&ctx.plugin))
    }),
    ("interpreter", |lua, ctx| {
        interpreter::create_interpreter_table(
            lua,
            &ctx.permissions,
            ctx.permissions.is_allowed(Permission::FsRead),
        )
    }),
    ("pwsh", |lua, ctx| {
        pwsh::create_pwsh_table(lua, &ctx.permissions)
    }),
    ("browser", |lua, ctx| {
        browser::create_browser_table(lua, &ctx.permissions)
    }),
    ("computer", |lua, ctx| {
        computer::create_computer_table(lua, &ctx.permissions)
    }),
    ("agent", |lua, ctx| {
        agent::create_agent_table(
            lua,
            Arc::clone(&ctx.plugin),
            &ctx.permissions,
            ctx.permissions.clone(),
        )
    }),
    ("keymap", |lua, ctx| {
        keymap::create_keymap_table(lua, Arc::clone(&ctx.plugin), ctx.permissions.clone())
    }),
    ("pack", |lua, _| pack::create_pack_read_table(lua)),
];

fn build_namespace(lua: &Lua, ctx: &GlobalCtx, name: &str) -> LuaResult<Option<Table>> {
    let Some(&(_, build)) = NAMESPACES.iter().find(|(namespace, _)| *namespace == name) else {
        return Ok(None);
    };
    #[cfg(test)]
    if let Some(counter) = lua.app_data_ref::<BuiltNamespaces>() {
        counter.0.fetch_add(1, Ordering::Relaxed);
    }
    build(lua, ctx).map(Some)
}

/// Builds every lazy namespace, for code that has to enumerate `maki` and
/// would otherwise see only the ones touched so far.
#[cfg(test)]
pub(crate) fn build_all_namespaces(maki: &Table) -> LuaResult<()> {
    for &(name, _) in NAMESPACES {
        let _: Value = maki.get(name)?;
    }
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Default)]
struct BuiltNamespaces(Arc<AtomicUsize>);

#[cfg(test)]
fn built_namespaces(lua: &Lua) -> Arc<AtomicUsize> {
    if let Some(counter) = lua.app_data_ref::<BuiltNamespaces>() {
        return Arc::clone(&counter.0);
    }
    let counter = Arc::new(AtomicUsize::new(0));
    lua.set_app_data(BuiltNamespaces(Arc::clone(&counter)));
    counter
}

pub(crate) fn create_maki_global(
    lua: &Lua,
    pending: PendingTools,
    pending_rules: PendingRules,
    owner: Owner,
    ui_action_tx: Option<UnboundedSender<UiAction>>,
    reach: &PluginReach,
    opts: PluginOpts,
) -> LuaResult<Table> {
    let plugin = Arc::clone(&owner.name);
    let maki = lua.create_table()?;
    let reach = reach.owned_by(Arc::clone(&plugin));
    let permissions = reach.permissions().clone();

    let api = tool::create_api_table(
        lua,
        pending,
        pending_rules,
        reach.clone(),
        Arc::clone(&plugin),
        opts,
        ui_action_tx.clone(),
    )?;
    autocmd::add_autocmd_methods(
        &api,
        lua,
        Arc::clone(&plugin),
        permissions.is_allowed(Permission::SessionRead),
    )?;
    action::add_action_methods(&api, lua, Arc::clone(&plugin), reach.clone())?;
    slot::add_slot_methods(&api, lua, Arc::clone(&plugin), permissions.clone())?;
    maki.set("api", api)?;
    warn_invalid_net_hosts(&plugin, reach.egress().declared());
    split::split__register(&maki, lua)?;
    regex::add_regex(&maki, lua)?;
    top::add_top_methods(&maki, lua, Arc::clone(&plugin))?;
    maki.set("NIL", Value::NULL)?;
    pack::add_packadd(lua, &maki)?;

    #[cfg(test)]
    built_namespaces(lua);

    // One egress value shared by the two namespaces that can open a socket, so
    // a provider registered through `maki.provider` is reachable from
    // `maki.net` without the manifest naming an origin only maki resolves.
    let ctx = GlobalCtx {
        plugin: Arc::clone(&plugin),
        permissions,
        egress: reach.egress().clone(),
        reach,
        owner,
        ui_action_tx: ui_action_tx.clone(),
    };

    // `notify` sits in the metatable's fallback table rather than on the `maki`
    // table itself, because Lua only fires `__newindex` for keys missing from
    // the raw table. That is what gives `maki.notify = fn` somewhere to be
    // caught and routed into the one shared slot, instead of quietly shadowing
    // notify for the assigning plugin alone. A namespace gets the same
    // treatment: `__index` builds it on first access and rawsets it, so later
    // reads skip the metamethod.
    let index = lua.create_table()?;
    top::notify__register(&index, lua, ui_action_tx, Arc::clone(&plugin))?;
    let lazy_index = lua.create_function(move |lua, (maki, key): (Table, String)| {
        if let Some(namespace) = build_namespace(lua, &ctx, &key)? {
            maki.raw_set(key.as_str(), &namespace)?;
            return Ok(Value::Table(namespace));
        }
        let meta = maki
            .metatable()
            .ok_or_else(|| mlua::Error::runtime("maki has no metatable"))?;
        let fallback: Table = meta.raw_get("__index_fallback")?;
        fallback.raw_get(key)
    })?;
    let notify_router = lua.create_function(
        move |lua, (t, k, v): (Table, String, Value)| match k.as_str() {
            "notify" => top::install_notify_handler(lua, Arc::clone(&plugin), v),
            _ => t.raw_set(k, v),
        },
    )?;
    let meta = lua.create_table()?;
    meta.set("__index", lazy_index)?;
    meta.set("__index_fallback", index)?;
    meta.set("__newindex", notify_router)?;
    maki.set_metatable(Some(meta))?;

    Ok(maki)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use maki_providers::plugin::DeclAuthority;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    /// The namespaces `create_maki_global` built eagerly before they moved to
    /// [`NAMESPACES`].
    const EAGER_NAMESPACES: &[&str] = &[
        "agent",
        "async",
        "base64",
        "browser",
        "computer",
        "env",
        "fn",
        "fs",
        "image",
        "interpreter",
        "json",
        "keymap",
        "log",
        "lsp",
        "mcp",
        "model",
        "net",
        "output",
        "pack",
        "plan",
        "provider",
        "pwsh",
        "review",
        "session",
        "task",
        "text",
        "treesitter",
        "ui",
        "uv",
        "version",
        "yaml",
    ];

    fn global(lua: &Lua) -> Table {
        let (ui_tx, _ui_rx) = unbounded_channel();
        create_maki_global(
            lua,
            Arc::default(),
            Arc::default(),
            Owner {
                name: Arc::from("lazy-test"),
                authority: DeclAuthority::ThirdParty,
                granted_providers: Arc::from(Vec::new()),
            },
            Some(ui_tx),
            &PluginReach::new(PluginPermissions::trusted()),
            Arc::default(),
        )
        .unwrap()
    }

    fn built(lua: &Lua) -> usize {
        built_namespaces(lua).load(Ordering::Relaxed)
    }

    #[test]
    fn touching_only_api_builds_no_namespace() {
        let lua = Lua::new();
        let maki = global(&lua);
        let _: Value = maki.get("api").unwrap();
        assert_eq!(
            built(&lua),
            0,
            "only maki.api is eager, of {} namespaces",
            NAMESPACES.len()
        );
    }

    #[test]
    fn build_all_builds_exactly_the_eager_namespaces() {
        let lua = Lua::new();
        let maki = global(&lua);
        build_all_namespaces(&maki).unwrap();
        assert_eq!(built(&lua), NAMESPACES.len());
        let tables: BTreeSet<String> = maki
            .pairs::<String, Value>()
            .map(Result::unwrap)
            .filter(|(_, value)| value.is_table())
            .map(|(key, _)| key)
            .collect();
        let expected: BTreeSet<String> = std::iter::once("api".to_owned())
            .chain(EAGER_NAMESPACES.iter().map(|name| (*name).to_owned()))
            .collect();
        assert_eq!(tables, expected);
    }

    #[test]
    fn a_lazily_built_namespace_behaves_like_the_eager_one() {
        let lua = Lua::new();
        lua.globals().set("maki", global(&lua)).unwrap();
        let decoded: i64 = lua
            .load(r#"return maki.json.decode('{"a":1}').a"#)
            .eval()
            .unwrap();
        assert_eq!(decoded, 1);
        assert!(built(&lua) > 0);
        assert!(maki_json_raw(&lua));
    }

    fn maki_json_raw(lua: &Lua) -> bool {
        let maki: Table = lua.globals().get("maki").unwrap();
        maki.raw_get::<Value>("json").unwrap().is_table()
    }
}
