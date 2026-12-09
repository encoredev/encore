//! Telemetry resource configuration for the SDK process.

use crate::{runtimepb, telemetry};

/// The telemetry resource of this process. One that hosts every service and
/// is none — an exec process, a system test's — says which in `whole_app`
/// (a `semconv::value::encore_process_mode`), and is named after the app.
pub(super) fn resource_config(
    environment: &runtimepb::Environment,
    deployment: &runtimepb::Deployment,
    whole_app: Option<&'static str>,
) -> telemetry::ResourceConfig {
    use runtimepb::environment::Type;
    use telemetry::semconv::value::encore_env_type;

    let (service_name, process_mode) = if let Some(mode) = whole_app {
        let app = if environment.app_slug.is_empty() {
            environment.app_id.clone()
        } else {
            environment.app_slug.clone()
        };
        (app, Some(mode))
    } else {
        let svc = deployment
            .hosted_services
            .first()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        (svc, None)
    };
    let env_type = match environment.env_type() {
        Type::Unspecified => "",
        Type::Development => encore_env_type::DEVELOPMENT,
        Type::Production => encore_env_type::PRODUCTION,
        Type::Ephemeral => encore_env_type::EPHEMERAL,
        Type::Test => encore_env_type::TEST,
    };
    telemetry::ResourceConfig {
        service_name,
        service_version: deployment.revision.clone(),
        app_slug: environment.app_slug.clone(),
        env_name: environment.env_name.clone(),
        env_type: env_type.to_string(),
        deploy_id: deployment.deploy_id.clone(),
        instance_id: telemetry::resource::process_instance_id().to_owned(),
        process_mode,
    }
}
