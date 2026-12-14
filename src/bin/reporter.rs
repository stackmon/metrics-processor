//! cloudmon-metrics-reporter - status-dashboard reporter.
//!
//! Post component status to the CloudMon status-dashboard API.
//!
#![doc(html_no_source)]

extern crate anyhow;

use anyhow::Context;
use cloudmon_metrics::config::OidcIdentity;
use cloudmon_metrics::sd::{
    build_auth_headers, build_component_id_cache, build_incident_data, create_incident,
    fetch_components, find_component_id, merge_component_attributes, Component, ComponentAttribute,
};
use cloudmon_metrics::{api::v1::ServiceHealthResponse, config::Config, types::AppState};

use reqwest::ClientBuilder;

use tokio::signal;
use tokio::time::{sleep, Duration};

use std::collections::HashMap;

use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const CLIENT_TIMEOUT_SECS: u64 = 2;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    //Enable logging
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    tracing::info!("starting cloudmon-metrics-reporter");

    // Parse config
    let config = Config::new("config.yaml").context("Failed to load config.yaml")?;

    // Fail closed: the service identity comes from the key file, which is read here once at startup
    let oidc_identity = config
        .status_dashboard
        .as_ref()
        .map(|sdb_config| sdb_config.oidc_identity())
        .transpose()
        .context("Invalid status_dashboard OIDC configuration")?;

    // Set up CTRL+C handlers
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    // Execute metric_watcher unless need to stop
    tokio::select! {
        res = metric_watcher(&config, oidc_identity.as_ref()) => {
            if let Err(e) = &res {
                tracing::error!(error = %e, "metric reporter stopped with an error");
            }
            // Fatal reporter errors must terminate the process with a non-zero exit code
            res.context("metric reporter failed")?;
        },
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("stopped cloudmon-metrics-reporter");

    Ok(())
}

async fn metric_watcher(
    config: &Config,
    oidc_identity: Option<&OidcIdentity>,
) -> anyhow::Result<()> {
    tracing::info!("starting metric reporter thread");
    // Init reqwest client
    let req_client: reqwest::Client = ClientBuilder::new()
        .timeout(Duration::from_secs(CLIENT_TIMEOUT_SECS))
        .build()
        .unwrap();
    // Endless loop
    let mut components: HashMap<String, HashMap<String, Component>> = HashMap::new();
    for env in config.environments.iter() {
        let comp_env_entry = components.entry(env.name.clone()).or_default();
        let mut env_attrs: Vec<ComponentAttribute> = Vec::new();
        if let Some(ref attrs) = env.attributes {
            for (key, val) in attrs.iter() {
                env_attrs.push(ComponentAttribute {
                    name: key.to_string(),
                    value: val.clone(),
                });
            }
        }

        for component in config.health_metrics.iter() {
            match component.1.component_name {
                Some(ref name) => {
                    comp_env_entry.insert(
                        component.0.clone(),
                        Component {
                            name: name.clone(),
                            attributes: merge_component_attributes(
                                &env_attrs,
                                component.1.component_attributes.as_ref(),
                            ),
                        },
                    );
                }
                None => {
                    tracing::warn!("No component_name is given for {}", component.1.service);
                }
            }
        }
    }

    // The convertor answers 409 "Environment for service not supported" for every service
    // with flag metrics missing for an environment. Such pairs are valid configuration
    // (a service that is not monitored in a region), so work out once which services each
    // environment queries, log the skipped ones once, and loop over the queried ones only.
    let mut health_state = AppState::new(config.clone());
    health_state.process_config();
    let mut queried_services: HashMap<String, Vec<String>> = HashMap::new();
    for env in config.environments.iter() {
        let skipped = health_state.unsupported_services(&env.name);
        if !skipped.is_empty() {
            tracing::info!(
                environment = env.name.as_str(),
                skipped_count = skipped.len(),
                skipped_services = ?skipped,
                "services with flag metrics missing for this environment will not be queried"
            );
        }
        queried_services.insert(env.name.clone(), health_state.supported_services(&env.name));
    }

    let sdb_config = config
        .status_dashboard
        .as_ref()
        .expect("Status dashboard section is missing");
    let oidc_identity =
        oidc_identity.context("Status Dashboard OIDC service identity is missing")?;

    // Initialize component ID cache at startup with retry logic (T024, T025, T026, T027)
    // Per FR-006: 3 retry attempts with 60-second delays
    // Per FR-007: Fail to start if all attempts fail
    let mut component_cache = None;
    let max_attempts = 3;

    for attempt in 1..=max_attempts {
        tracing::info!(
            attempt = attempt,
            max_attempts = max_attempts,
            "attempting to fetch components from Status Dashboard"
        );

        // D6: a fresh token is requested per authenticated call, it is never reused or cached
        let headers = build_auth_headers(oidc_identity)
            .await
            .context("Failed to obtain Status Dashboard authorization headers")?;

        match fetch_components(&req_client, &sdb_config.url, &headers).await {
            Ok(components) => {
                tracing::info!(
                    attempt = attempt,
                    component_count = components.len(),
                    "successfully fetched components from Status Dashboard"
                );
                component_cache = Some(build_component_id_cache(components));
                break;
            }
            Err(e) => {
                // T027: Warning logging for each failed attempt with attempt number
                if attempt < max_attempts {
                    tracing::warn!(
                        error = %e,
                        attempt = attempt,
                        max_attempts = max_attempts,
                        retry_delay_seconds = 60,
                        "failed to fetch components, will retry after delay"
                    );
                    // T025: 60-second delay between retry attempts
                    sleep(Duration::from_secs(60)).await;
                } else {
                    // T026: Final failure after all attempts
                    tracing::error!(
                        error = %e,
                        attempt = attempt,
                        max_attempts = max_attempts,
                        "failed to fetch components after all retry attempts, reporter cannot start"
                    );
                }
            }
        }
    }

    // T026: Error return from metric_watcher if cache load fails per FR-007
    let mut component_cache = match component_cache {
        Some(cache) => cache,
        None => {
            anyhow::bail!("component cache initialization failed, exiting metric_watcher");
        }
    };

    loop {
        // For every env from config
        for env in config.environments.iter() {
            tracing::trace!("env {:?}", env);
            // For every health_metric service the convertor can evaluate in this env
            for service in queried_services.get(&env.name).into_iter().flatten() {
                tracing::trace!("Service {:?}", service);
                // Query metric-convertor for the status (includes metric states and matched expression)
                match req_client
                    .get(format!(
                        "http://localhost:{}/api/v1/health",
                        config.server.port
                    ))
                    // Query env/service for time [query_from...query_to]
                    .query(&[
                        ("environment", env.name.clone()),
                        ("service", service.clone()),
                        ("from", config.health_query.query_from.clone()),
                        ("to", config.health_query.query_to.clone()),
                    ])
                    .send()
                    .await
                {
                    Ok(rsp) => {
                        if rsp.status().is_client_error() {
                            tracing::error!("Got API error {:?}", rsp.text().await);
                        } else {
                            // Try to parse response
                            match rsp.json::<ServiceHealthResponse>().await {
                                Ok(mut data) => {
                                    tracing::debug!("response {:?}", data);
                                    // Peek at last metric in the vector
                                    if let Some(last) = data.metrics.pop() {
                                        // Is metric showing issues? (weight > 0 means degraded or outage)
                                        let impact = last.weight;
                                        if impact > 0 {
                                            let comp = components
                                                .get(&env.name)
                                                .unwrap()
                                                .get(service)
                                                .unwrap();

                                            // T017: Find component ID in cache (cache miss detection)
                                            let mut component_id =
                                                find_component_id(&component_cache, comp);

                                            // T018: If component not found, refresh cache once per FR-005
                                            if component_id.is_none() {
                                                tracing::info!(
                                                    component_name = comp.name.as_str(),
                                                    service = service.as_str(),
                                                    environment = env.name.as_str(),
                                                    "component not found in cache, attempting cache refresh"
                                                );

                                                match build_auth_headers(oidc_identity).await {
                                                    Ok(headers) => {
                                                        match fetch_components(
                                                            &req_client,
                                                            &sdb_config.url,
                                                            &headers,
                                                        )
                                                        .await
                                                        {
                                                            Ok(components) => {
                                                                tracing::info!(
                                                                    component_count =
                                                                        components.len(),
                                                                    "cache refreshed"
                                                                );
                                                                component_cache =
                                                                    build_component_id_cache(
                                                                        components,
                                                                    );
                                                                component_id = find_component_id(
                                                                    &component_cache,
                                                                    comp,
                                                                );
                                                            }
                                                            Err(e) => {
                                                                tracing::warn!(
                                                                    error = %e,
                                                                    component_name =
                                                                        comp.name.as_str(),
                                                                    "failed to refresh component cache"
                                                                );
                                                            }
                                                        }
                                                    }
                                                    Err(e) => {
                                                        tracing::error!(
                                                            error = %e,
                                                            component_name = comp.name.as_str(),
                                                            "failed to obtain authorization headers, skipping component cache refresh"
                                                        );
                                                    }
                                                }
                                            }

                                            // Process component if found
                                            match component_id {
                                                Some(id) => {
                                                    // Build incident data with impact for Status Dashboard
                                                    let incident_data = build_incident_data(
                                                        id,
                                                        impact,
                                                        last.timestamp as i64,
                                                    );

                                                    // Format triggered metric details for logging
                                                    let triggered_metrics: Vec<String> = last
                                                        .triggered_metric_details
                                                        .iter()
                                                        .map(|m| {
                                                            format!(
                                                                "{}(query={}, op={}, threshold={})",
                                                                m.name, m.query, m.op, m.threshold
                                                            )
                                                        })
                                                        .collect();

                                                    // Include full decision context: query parameters, metric details, matched expression
                                                    tracing::info!(
                                                        environment = env.name.as_str(),
                                                        service = service.as_str(),
                                                        component_name = comp.name.as_str(),
                                                        component_id = id,
                                                        query_from = config.health_query.query_from.as_str(),
                                                        query_to = config.health_query.query_to.as_str(),
                                                        metric_timestamp = last.timestamp,
                                                        impact = impact,
                                                        triggered_metrics = ?triggered_metrics,
                                                        matched_expression = last.matched_expression.as_deref().unwrap_or("none"),
                                                        "creating incident: health metric indicates service degradation"
                                                    );

                                                    match build_auth_headers(oidc_identity).await {
                                                        Ok(headers) => {
                                                            match create_incident(
                                                                &req_client,
                                                                &sdb_config.url,
                                                                &headers,
                                                                &incident_data,
                                                            )
                                                            .await
                                                            {
                                                                Ok(_) => {
                                                                    tracing::info!(
                                                                        component_id = id,
                                                                        impact = impact,
                                                                        "incident created successfully"
                                                                    );
                                                                }
                                                                Err(e) => {
                                                                    tracing::error!(
                                                                        error = %e,
                                                                        component_id = id,
                                                                        service = service
                                                                            .as_str(),
                                                                        environment = env
                                                                            .name
                                                                            .as_str(),
                                                                        "failed to create incident"
                                                                    );
                                                                }
                                                            }
                                                        }
                                                        Err(e) => {
                                                            tracing::error!(
                                                                error = %e,
                                                                component_id = id,
                                                                service = service.as_str(),
                                                                environment = env.name.as_str(),
                                                                "failed to obtain authorization headers, skipping incident creation"
                                                            );
                                                        }
                                                    }
                                                }
                                                None => {
                                                    // T019, T020: Warning logging and continue to next service
                                                    tracing::warn!(
                                                        component_name = comp.name.as_str(),
                                                        service = service.as_str(),
                                                        environment = env.name.as_str(),
                                                        "component not found in cache even after refresh, skipping incident creation"
                                                    );
                                                    // Continue to next service (no retry on incident creation)
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!("Cannot process response: {}", e);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Error: {}", e);
                    }
                }
            }
        }
        // Sleep for some time
        sleep(Duration::from_secs(60)).await;
    }
}
