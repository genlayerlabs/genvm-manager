use super::*;

#[test]
fn availability_check_treats_provider_fields_as_literals() {
    let config = LlmProviderConfig {
        host: "https://example.org/${exeDir}".to_owned(),
        provider: llm::config::Provider::OpenaiCompatible,
        model: "${genvmVersion}".to_owned(),
        key: "${ENV[PATH]}".to_owned(),
    };
    let backend = build_check_backend(&config).unwrap();

    assert_eq!(backend.key, config.key);
    assert_eq!(backend.host, config.host);
    assert!(
        backend.script_config.models.contains_key(&config.model),
        "{:?}",
        backend.script_config.models
    );
}
