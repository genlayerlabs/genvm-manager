use std::collections::HashMap;

fn load_shipped(name: &str) -> serde_json::Value {
    let path = format!("{}/../install/config/{name}", env!("CARGO_MANIFEST_DIR"));
    genvm_common::load_config(HashMap::new(), &path).unwrap()
}

#[test]
fn the_shipped_manager_config_loads() {
    serde_json::from_value::<crate::manager::Config>(load_shipped("genvm-manager.yaml")).unwrap();
}

#[test]
fn the_shipped_llm_config_loads() {
    serde_json::from_value::<crate::llm::config::Config>(load_shipped("genvm-module-llm.yaml"))
        .unwrap();
}

#[test]
fn the_shipped_web_config_loads() {
    serde_json::from_value::<crate::web::config::Config>(load_shipped("genvm-module-web.yaml"))
        .unwrap();
}

fn shipped_web_config_with(vars: &[(&str, &str)]) -> crate::web::config::Config {
    let path = format!(
        "{}/../install/config/genvm-module-web.yaml",
        env!("CARGO_MANIFEST_DIR")
    );
    let value = genvm_common::yaml::from_reader(std::fs::File::open(path).unwrap()).unwrap();
    let mut vars: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    vars.insert("exeDir".to_owned(), String::new());
    let value = genvm_common::templater::patch_config(
        &vars,
        value,
        &genvm_common::templater::DOLLAR_UNFOLDER_RE,
    )
    .unwrap();
    serde_json::from_value(value).unwrap()
}

#[test]
fn the_shipped_web_config_takes_the_sidecar_tokens_from_env() {
    let config = shipped_web_config_with(&[("ENV[GENVM_WEBDRIVER_TOKEN]", "env-secret")]);
    assert_eq!(config.webdriver_token.get(), Some("env-secret"));
    assert_eq!(config.proxy_token.get(), Some("env-secret"));
}

#[test]
fn the_shipped_web_config_sends_no_sidecar_tokens_when_env_is_unset() {
    let config = shipped_web_config_with(&[]);
    assert_eq!(config.webdriver_token.get(), None);
    assert_eq!(config.proxy_token.get(), None);
}
