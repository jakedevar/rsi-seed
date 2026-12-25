use crate::claude::LaunchConfig;

pub(crate) fn launch_config_for_provider_test(query: &str) -> LaunchConfig {
    LaunchConfig::for_query(query)
}
