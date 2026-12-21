use super::*;

pub const NO_LINES: &str = "runner_forks: []\nexecutor_versions: {}\n";

pub async fn app_ctx(
    default_network: serde_json::Value,
    manifest: &str,
    make_run_ctx: impl FnOnce(&Config) -> run::Ctx,
) -> sync::DArc<AppContext> {
    let manifest_path = std::env::temp_dir().join(format!(
        "genvm-manager-test-{}.yaml",
        rand::random::<u128>()
    ));
    std::fs::write(&manifest_path, manifest).unwrap();
    let config: sync::DArc<Config> = sync::DArc::new(
        serde_json::from_value(serde_json::json!({
            "threads": 1,
            "blocking_threads": 1,
            "log_disable": "",
            "manifest_path": manifest_path,
            "chainforks_path": concat!(env!("CARGO_MANIFEST_DIR"), "/../install/data/genvm-chainforks.json"),
            "default_network": default_network,
        }))
        .unwrap(),
    );
    let ver_ctx = versioning::Ctx::new(config.clone()).await;
    std::fs::remove_file(manifest_path).unwrap();
    let (cancel, _) = cancellation::make();
    sync::DArc::new(AppContext {
        mod_ctx: modules::Ctx::new(cancel.clone()),
        cancel,
        run_ctx: make_run_ctx(&config),
        config,
        ver_ctx: ver_ctx.unwrap(),
    })
}
