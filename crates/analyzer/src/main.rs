use anyhow::Context;
use newhatch_analyzer::{
    api::{self, ApiState},
    auth::AuthConfig,
    capture,
    collector::{self, CollectorRegistry},
    config::{AnalyzerMode, Config},
    flow::{self, FlowOptions},
    storage::{self, Catalog},
};
use regex::bytes::Regex;
use tokio::sync::watch;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                    !metadata.target().starts_with("tower_sessions")
                        && !metadata.target().starts_with("tower_cookies")
                }))
                .with_filter(
                    EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| EnvFilter::new("newhatch=info")),
                ),
        )
        .init();

    let auth = AuthConfig::from_env()?;
    let config = Config::from_env()?;
    let catalog = Catalog::open(config.sqlite_path())?;
    catalog.refresh_chain_auth(&config.data_dir)?;
    let flag_regex = Regex::new(&config.flag_regex).context("compile FLAG_REGEX")?;
    catalog.refresh_flag_metadata(&config.data_dir, &flag_regex)?;
    let storage = storage::start_writer(
        catalog.clone(),
        config.data_dir.clone(),
        config.segment_duration,
        config.segment_retention_count,
        config.storage_queue_capacity,
    )?;
    let flows = flow::start_workers(
        FlowOptions {
            workers: config.flow_workers,
            queue_capacity: config.packet_queue_capacity / config.flow_workers.max(1),
            idle_timeout: config.flow_idle_timeout,
            max_active_flows_per_worker: config.max_active_flows_per_worker,
            max_stream_bytes: config.max_stream_bytes,
            flag_regex: flag_regex.clone(),
        },
        storage,
    );

    let (source_revision, capture_revision) = watch::channel(0u64);
    let collectors = CollectorRegistry::default();
    match config.analyzer_mode {
        AnalyzerMode::Local => {
            let capture_interface = config.capture_interface.clone();
            let capture_catalog = catalog.clone();
            let workers = flows.senders.clone();
            tokio::spawn(async move {
                if let Err(error) = capture::run(
                    capture_interface,
                    capture_catalog,
                    capture_revision,
                    workers,
                )
                .await
                {
                    tracing::error!(error = ?error, "capture task stopped");
                }
            });
        }
        AnalyzerMode::Remote => {
            let address = config.collector_listen_addr;
            let allowed_ips = config.collector_allowed_ips.clone();
            let receiver_catalog = catalog.clone();
            let workers = flows.senders.clone();
            let receiver_collectors = collectors.clone();
            tokio::spawn(async move {
                if let Err(error) = collector::run_receiver(
                    address,
                    allowed_ips,
                    receiver_catalog,
                    capture_revision,
                    workers,
                    receiver_collectors,
                )
                .await
                {
                    tracing::error!(error = ?error, "collector receiver stopped");
                }
            });
        }
    }

    api::serve(
        config.listen_addr,
        ApiState {
            exports: newhatch_analyzer::exports::ExportStore::start(
                &config.data_dir,
                catalog.clone(),
            )?,
            catalog,
            data_dir: config.data_dir,
            source_revision,
            flag_regex,
            collectors,
            analyzer_mode: config.analyzer_mode,
            rule_highlighting_enabled: config.rule_highlighting_enabled,
            chain_query_limits: config.chain_query_limits,
        },
        auth,
    )
    .await
}
