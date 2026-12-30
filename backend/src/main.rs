#![allow(
    clippy::collapsible_if,
    clippy::type_complexity,
    clippy::needless_range_loop,
    clippy::extend_with_drain,
    dead_code
)]
// The futures of the engine are nested deeply.
#![recursion_limit = "256"]

mod api;
mod config;
mod engine;
mod grpc;
mod metrics;
mod models;
#[cfg(feature = "seq")]
mod seq;
mod store;
mod swagger;
mod swagger_compat;

use actix_cors::Cors;
use actix_web::{App, HttpServer, middleware, web};
use tracing_actix_web::TracingLogger;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use utoipa_swagger_ui::SwaggerUi;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let env_filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());

    let fmt_layer = tracing_subscriber::fmt::layer();

    let registry = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer);

    // If SEQ_URL is set, also ship events to Seq
    #[cfg(feature = "seq")]
    {
        if let Ok(seq_url) = std::env::var("SEQ_URL") {
            let api_key = std::env::var("SEQ_API_KEY").ok();
            let seq_layer = seq::SeqLayer::new(seq_url.clone(), api_key);
            registry.with(seq_layer).init();
            tracing::info!(seq_url = %seq_url, "Seq logging enabled");
        } else {
            registry.init();
        }
    }
    #[cfg(not(feature = "seq"))]
    {
        registry.init();
    }

    let cfg = config::AppConfig::from_env();

    let skip_migrations = std::env::var("SKIP_MIGRATIONS").unwrap_or_default() == "true";
    let migrate_only = std::env::var("MIGRATE_ONLY").unwrap_or_default() == "true";

    // Create shard pools — one per database URL
    let mut shard_pools = Vec::with_capacity(cfg.shard_database_urls.len());
    for (i, url) in cfg.shard_database_urls.iter().enumerate() {
        let pool =
            store::postgres::create_pool_with_options(url, cfg.slow_query_threshold_ms).await;
        if !skip_migrations {
            store::postgres::run_migrations_for_shard(&pool, &i.to_string()).await;
            tracing::info!(shard = i, "Shard database connected and migrated");
        } else {
            tracing::info!(shard = i, "Shard database connected (migrations skipped)");
        }
        shard_pools.push(pool);
    }
    tracing::info!(num_shards = shard_pools.len(), "Sharded pool initialized");

    if migrate_only {
        tracing::info!("Migrations complete — exiting (MIGRATE_ONLY=true)");
        return Ok(());
    }

    // Optional read-replica pools
    let mut replica_pools = Vec::new();
    if !cfg.replica_database_urls.is_empty() {
        for (i, url) in cfg.replica_database_urls.iter().enumerate() {
            let pool = store::postgres::create_replica_pool(url, cfg.slow_query_threshold_ms).await;
            tracing::info!(shard = i, "Read replica connected");
            replica_pools.push(pool);
        }
        tracing::info!(
            num_replicas = replica_pools.len(),
            "Read replicas initialized"
        );
    }

    // Initialize sharded Redis pool from comma-separated URLs
    let redis_urls: Vec<String> = cfg
        .redis_urls
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();

    let redis_pool = store::redis::ShardedRedis::new_async(&redis_urls)
        .await
        .expect("Failed to create sharded Redis pool");

    let sharded_pool = engine::ShardedPool::new(shard_pools).with_replicas(replica_pools);

    #[cfg(feature = "kafka")]
    let queue = store::kafka::KafkaTaskQueue::new(&cfg.kafka_brokers)
        .expect("Failed to create Kafka task queue");

    #[cfg(not(feature = "kafka"))]
    let queue = store::redis_queue::RedisTaskQueue::new(
        redis_pool.clone(),
        store::redis::ShardedRedis::for_polls(&redis_urls)
            .await
            .expect("Failed to create Redis pool for polls"),
    );

    // Optional S3-compatible external payload storage (MinIO, AWS S3, etc.)
    #[cfg(feature = "external-storage")]
    let external_storage = if cfg.external_storage_enabled {
        match store::s3::ExternalPayloadStorage::from_env() {
            Ok(s3) => {
                if let Err(e) = s3.ensure_bucket().await {
                    tracing::warn!(error = %e, "Could not ensure S3 bucket exists — continuing anyway");
                }
                tracing::info!("External payload storage (S3/MinIO) enabled");
                Some(s3)
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to initialize external storage — disabled");
                None
            }
        }
    } else {
        None
    };

    let engine = engine::WorkflowEngine::with_cache_size(
        sharded_pool.clone(),
        redis_pool.clone(),
        queue,
        #[cfg(feature = "external-storage")]
        external_storage,
        cfg.def_cache_max_entries,
    )
    .with_sweeper_config(cfg.sweeper_min_interval_secs, cfg.sweeper_max_interval_secs);

    // Register Prometheus metrics
    metrics::register_metrics();

    // Start background sweeper for orphaned/stale tasks
    engine::WorkflowEngine::start_background_sweeper(std::sync::Arc::new(engine.clone()));

    // Queue task retries when their delay ends
    engine::WorkflowEngine::start_retry_dispatcher(std::sync::Arc::new(engine.clone()));

    // Start cron and one-time schedules on time, independent of the sweeper interval
    engine::WorkflowEngine::start_scheduler(std::sync::Arc::new(engine.clone()));

    let openapi = swagger::build_openapi();

    // Build GraphQL schema (only when graphql feature is enabled)
    #[cfg(feature = "graphql")]
    let graphql_schema = api::graphql::build_schema(std::sync::Arc::new(engine.clone()));

    // ── gRPC server (dedicated multi-thread runtime) ──────────────────
    let grpc_engine = std::sync::Arc::new(engine.clone());
    let grpc_addr: std::net::SocketAddr = format!("{}:{}", cfg.host, cfg.grpc_port)
        .parse()
        .expect("Invalid gRPC address");
    tracing::info!("Starting gRPC server on {}", grpc_addr);
    let grpc_router = grpc::grpc_router(grpc_engine);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(num_cpus::get())
            .enable_all()
            .build()
            .expect("Failed to build gRPC tokio runtime");
        rt.block_on(async move {
            if let Err(e) = grpc_router.serve(grpc_addr).await {
                tracing::error!(error = %e, "gRPC server failed");
            }
        });
    });

    tracing::info!("Starting Rust Conductor on {}:{}", cfg.host, cfg.port);
    tracing::info!(
        "Swagger UI available at http://{}:{}/swagger-ui/",
        cfg.host,
        cfg.port
    );
    #[cfg(feature = "graphql")]
    tracing::info!(
        "GraphQL playground at http://{}:{}/api/graphql",
        cfg.host,
        cfg.port
    );

    let cors_origin = cfg.cors_origin.clone();
    let rate_limit_redis = redis_pool.clone();
    let rate_limit_enabled = cfg.rate_limit_enabled;
    let rate_limit_max_requests = cfg.rate_limit_max_requests;
    let rate_limit_window_secs = cfg.rate_limit_window_secs;

    if !rate_limit_enabled {
        tracing::info!("Rate limiting is DISABLED (RATE_LIMIT_ENABLED=false)");
    }

    HttpServer::new(move || {
        let cors = if let Some(ref origin) = cors_origin {
            Cors::default()
                .allowed_origin(origin)
                .allow_any_method()
                .allow_any_header()
                .max_age(3600)
        } else {
            Cors::default()
                .allow_any_origin()
                .allow_any_method()
                .allow_any_header()
                .max_age(3600)
        };

        let json_cfg = web::JsonConfig::default()
            .limit(10 * 1024 * 1024) // 10MB payload limit
            .error_handler(|e, _| {
                let status = actix_web::ResponseError::status_code(&e);
                let body = engine::error_body(status, &format!("JSON parse error: {e}"));
                let response = actix_web::HttpResponse::build(status).json(body);
                actix_web::error::InternalError::from_response(e, response).into()
            });

        let rate_limiter = api::rate_limit::RateLimiter::new(
            rate_limit_redis.clone(),
            rate_limit_max_requests,
            rate_limit_window_secs,
        );

        let app = App::new()
            .wrap(cors)
            .wrap(TracingLogger::default())
            .wrap(middleware::Compress::default())
            .wrap(middleware::Condition::new(rate_limit_enabled, rate_limiter))
            .wrap(metrics::PrometheusMetricsMiddleware);

        let app = app
            .app_data(json_cfg)
            .app_data(web::Data::new(redis_pool.clone()))
            .app_data(web::Data::new(engine.clone()));

        #[cfg(feature = "graphql")]
        let app = app.app_data(web::Data::new(graphql_schema.clone()));

        app.configure(api::configure).service(
            SwaggerUi::new("/swagger-ui/{_:.*}").url("/api-docs/openapi.json", openapi.clone()),
        )
    })
    .workers(num_cpus::get())
    .keep_alive(std::time::Duration::from_secs(75))
    .client_request_timeout(std::time::Duration::from_secs(60))
    .bind(format!("{}:{}", cfg.host, cfg.port))?
    .run()
    .await
}
