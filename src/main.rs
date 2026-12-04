mod config;
mod helpers;
mod models;
mod routes;
mod services;
mod state;
mod traced;

use actix_web::{middleware, web, App, HttpResponse};
use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

use config::{AppConfig, MetadataStorage};
use models::video::VideoBackend;
use models::video_db::DbBackend;
use models::video_file::FileBackend;
use services::cloudfront::CloudfrontService;
use services::downloader::DownloaderService;
use services::ffmpeg::FfmpegService;
use services::ffprobe::FfprobeService;
use services::mediaconvert::MediaConvertService;
use services::s3::S3Service;
use state::AppState;

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    hs_utils::healthcheck::check_subcommand(
        AppConfig::load().map(|c| c.server.port).unwrap_or(3000),
    );

    if let Err(e) = run().await {
        eprintln!("Fatal error: {:#}", e);
        std::process::exit(1);
    }
    Ok(())
}

/// `argv[1] == "transcode-sweep"` → `Some(batch)`, from the optional positional
/// `argv[2]`. Returns `None` for a normal server start.
///
/// Parsed by hand rather than handed to a CLI crate because this is the second
/// subcommand in the binary and the first (`healthcheck`) is argv-matched too — a
/// dependency would be more machinery than the feature.
fn transcode_sweep_subcommand() -> Option<Option<u32>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("transcode-sweep") {
        return None;
    }
    // A value that is present but unparseable is a typo in a cron line. Say so;
    // still run, because refusing to sweep over a malformed argument is the worse
    // failure.
    let batch = args.next().and_then(|raw| match raw.parse() {
        Ok(v) => Some(v),
        Err(_) => {
            tracing::warn!("transcode-sweep: ignoring unparseable batch size {raw:?}");
            None
        }
    });
    Some(batch)
}

async fn run() -> Result<()> {
    let cfg = AppConfig::load().context("Failed to load application config")?;

    // Held for the whole of `run`; dropping it flushes the exporters (see
    // `flush_otel`).
    let otel = hs_utils::otel::init(&cfg.log.level, &cfg.otel)?;

    info!("video-service starting on port {}", cfg.server.port);

    if cfg.server.api_key.trim().is_empty() {
        tracing::warn!("server.apiKey is empty: /api is unauthenticated");
    }

    // Refuses to start on `storage: "file"` unless `allowLocalDisk` opts in.
    let storage = cfg.video_metadata.resolve_storage()?;
    let backend: Arc<dyn VideoBackend> = match storage {
        MetadataStorage::Db => {
            info!("Using PostgreSQL backend, running migrations…");
            let pool = hs_utils::db::build_pool(&cfg.db).await?;
            run_migrations(&pool).await?;
            Arc::new(DbBackend::new(pool))
        }
        MetadataStorage::DevLocalDisk => {
            tracing::warn!(
                "DEV ONLY: video metadata is stored as JSON files on local disk at {} \
                 (videoMetadata.storage=\"file\", allowLocalDisk=true). It is lost when \
                 the container goes and is not shared between replicas. Never deploy this.",
                cfg.video_metadata.parent_path
            );
            Arc::new(FileBackend::new(cfg.video_metadata.parent_path.clone()))
        }
    };

    let cf_service = CloudfrontService::new(&cfg.cloudfront)
        .context("Failed to initialise CloudFront service")?;

    info!("S3 bucket: {}", cfg.s3.bucket_name);
    // Worth stating at startup: an unsigned distribution serves every object to
    // anyone who can guess a key, and the difference is otherwise invisible until
    // someone checks a URL by hand.
    info!(
        "CloudFront: {} ({})",
        if cf_service.is_signing() {
            "signing URLs"
        } else {
            "NOT signing — URLs are public"
        },
        if cfg.cloudfront.url.is_empty() {
            "no url configured"
        } else {
            &cfg.cloudfront.url
        }
    );

    let app_state = web::Data::new(AppState {
        s3: S3Service::new(&cfg.s3),
        cf: cf_service,
        probe: FfprobeService::new(&cfg.ffmpeg),
        ffmpeg: FfmpegService::new(&cfg.ffmpeg),
        mediaconvert: MediaConvertService::new(&cfg.mediaconvert, &cfg.s3),
        downloader: DownloaderService::new(),
        backend,
        config: cfg.clone(),
    });

    // `video-service transcode-sweep [n]` — run one pass and exit, instead of
    // serving. Same shape as the `healthcheck` subcommand, and for the same reason:
    // it needs the service's own config, credentials and AWS clients, so a shell
    // script cannot stand in for it. It buys two things the in-process loop does not:
    //
    //   * an **external** scheduler can drive the sweep with `transcodeSweep.enabled`
    //     left false, which is the right shape when you want one node clearing the
    //     backlog on a schedule you control rather than every replica deciding for
    //     itself;
    //   * a **manual** trigger, to drain a backlog or watch the claim behave,
    //     without waiting out an interval or restarting anything.
    //
    // It takes the same lease as the loop does, so running it by hand while the loop
    // is on is safe — the two cannot pick the same video.
    if let Some(batch) = transcode_sweep_subcommand() {
        let result = services::sweeper::run_once(&app_state, batch).await;
        flush_otel(otel, cfg.otel.enabled).await;
        return result;
    }

    // Gated here rather than inside the loop so the "it will do nothing" case is one
    // line at startup instead of silence. Only the Postgres backend can claim a
    // video exclusively; on the file backend every replica would submit its own
    // MediaConvert job for the same video, which is a duplicated bill rather than
    // merely duplicated work.
    if cfg.transcode.transcode_sweep.is_enabled() {
        if storage == MetadataStorage::Db {
            services::sweeper::spawn(app_state.clone().into_inner());
        } else {
            tracing::warn!(
                "transcode sweep is enabled but videoMetadata.storage is {:?}; \
                 only the db backend can claim a video exclusively, so the sweep is \
                 disabled — set storage to \"db\" to use it",
                cfg.video_metadata.storage
            );
        }
    } else if cfg.mediaconvert.is_configured() {
        // Worth saying out loud. Unlike the image service, where a missing sweep only
        // delays variants that an explicit request could still produce, here it means
        // submitted jobs are never written back at all.
        tracing::warn!(
            "transcode sweep is off — MediaConvert jobs will be submitted but their \
             results will never be recorded. Set transcode.transcodeSweep.enabled, or \
             drive `video-service transcode-sweep` from a scheduler."
        );
    }

    let port = cfg.server.port;
    let api_key = cfg.server.api_key.clone();

    // actix stops gracefully on SIGTERM and SIGINT by itself, so `run` returns
    // under `docker stop` and the flush below gets to run.
    hs_utils::server::run(port, move || {
        App::new()
            // /healthcheck is polled constantly by the load balancer — keep it out
            // of the request log. No client address, referer or user agent: with
            // otel on, these lines are exported.
            .wrap(middleware::Logger::new("\"%r\" %s %b %T").exclude("/healthcheck"))
            // One server span per request, named by route template, continuing the
            // caller's traceparent. /healthcheck is a debug span, so the load
            // balancer's polling is not exported.
            .wrap(hs_utils::otel::actix_trace())
            .app_data(app_state.clone())
            .configure(|c| configure_app(c, api_key.clone()))
    })
    .await?;

    flush_otel(otel, cfg.otel.enabled).await;
    Ok(())
}

/// How long shutdown waits for the exporters to flush before giving up on them.
const OTEL_FLUSH_DEADLINE: Duration = Duration::from_secs(5);

/// Drop the otel guard (which flushes the exporters) under a deadline, so an
/// unreachable collector cannot hold the process past `docker stop`'s grace
/// period.
async fn flush_otel(otel: hs_utils::otel::OtelGuard, enabled: bool) {
    let started = std::time::Instant::now();
    let flushed = tokio::time::timeout(
        OTEL_FLUSH_DEADLINE,
        tokio::task::spawn_blocking(move || drop(otel)),
    )
    .await;

    // `warn!` on the timeout arm: spans were dropped, which is a degraded shutdown.
    if flushed.is_err() {
        tracing::warn!(
            shutdown.otel_flush_ms = started.elapsed().as_millis(),
            shutdown.otel_flush_timed_out = true,
            otel.enabled = enabled,
            "shutdown complete, but the otel flush hit its deadline and spans were dropped"
        );
    } else {
        tracing::info!(
            shutdown.otel_flush_ms = started.elapsed().as_millis(),
            shutdown.otel_flush_timed_out = false,
            otel.enabled = enabled,
            "shutdown complete"
        );
    }
}

/// Every route, and which of them need `X-Api-Key`.
///
/// Open: `/healthcheck` (the Docker/LB probe sends no key), the `/test` upload page,
/// and the two browser-facing routes in [`routes::configure_public`] (the HLS
/// cookie route and the `r/` redirect), since a browser cannot send the header.
/// Everything else under `/api` is behind [`hs_utils::middleware::ApiKey`]; an empty
/// key lets all of it through (warned at startup), so the code can ship before the
/// fleet secret holds a key.
fn configure_app(cfg: &mut web::ServiceConfig, api_key: String) {
    cfg.route(
        "/healthcheck",
        web::get().to(|| async { HttpResponse::Ok().body("OK") }),
    )
    // Before the scope, so these match here rather than inside it.
    .configure(routes::configure_public)
    // A non-empty scope, so it doesn't swallow 404s the way web::scope("") would.
    .service(
        web::scope("/api")
            .wrap(hs_utils::middleware::ApiKey(api_key))
            .configure(routes::configure),
    )
    .route("/test", web::get().to(test_page))
    .route("/test/", web::get().to(test_page));
}

async fn test_page() -> HttpResponse {
    static HTML: &str = include_str!("../static/index.html");
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(HTML)
}

async fn run_migrations(pool: &sqlx::PgPool) -> Result<()> {
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .context("Failed to run database migrations")?;
    info!("Database migrations completed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, test};

    /// Real routes over a throwaway dev-disk backend (empty, so lookups 404),
    /// unsigned CloudFront and unconfigured MediaConvert. Nothing reaches AWS or
    /// Postgres.
    fn state(dir: &std::path::Path) -> web::Data<AppState> {
        let cfg = AppConfig::default();
        web::Data::new(AppState {
            s3: S3Service::new(&cfg.s3),
            cf: CloudfrontService::new(&cfg.cloudfront).unwrap(),
            probe: FfprobeService::new(&cfg.ffmpeg),
            ffmpeg: FfmpegService::new(&cfg.ffmpeg),
            mediaconvert: MediaConvertService::new(&cfg.mediaconvert, &cfg.s3),
            downloader: DownloaderService::new(),
            backend: Arc::new(FileBackend::new(dir.display().to_string())),
            config: cfg,
        })
    }

    async fn status(api_key: &str, path: &str, sent_key: Option<&str>) -> StatusCode {
        let dir = tempfile::tempdir().unwrap();
        let key = api_key.to_string();
        let app = test::init_service(
            App::new()
                .app_data(state(dir.path()))
                .configure(move |c| configure_app(c, key.clone())),
        )
        .await;
        let mut req = test::TestRequest::get().uri(path);
        if let Some(k) = sent_key {
            req = req.insert_header(("X-Api-Key", k));
        }
        test::call_service(&app, req.to_request()).await.status()
    }

    const LIST: &str = "/api/category/list";
    const VIDEO: &str = "/api/video/00000000-0000-4000-8000-000000000000";

    #[actix_web::test]
    async fn a_configured_key_is_required_on_api_routes() {
        assert_eq!(status("k3y", LIST, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status("k3y", LIST, Some("wrong")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status("k3y", VIDEO, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status("k3y", LIST, Some("k3y")).await, StatusCode::OK);
        assert_eq!(
            status("k3y", VIDEO, Some("k3y")).await,
            StatusCode::NOT_FOUND
        );
    }

    #[actix_web::test]
    async fn an_empty_key_leaves_api_open() {
        assert_eq!(status("", LIST, None).await, StatusCode::OK);
        assert_eq!(status("", VIDEO, None).await, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn health_test_page_and_browser_routes_stay_open() {
        assert_eq!(status("k3y", "/healthcheck", None).await, StatusCode::OK);
        assert_eq!(status("k3y", "/test", None).await, StatusCode::OK);
        // Both reach their handlers (404: no such video), not the key check.
        let id = "00000000-0000-4000-8000-000000000000";
        let redirect = format!("/api/video/r/{id}/proxy");
        let cookies = format!("/api/video/{id}/cookies/hls");
        assert_eq!(status("k3y", &redirect, None).await, StatusCode::NOT_FOUND);
        assert_eq!(status("k3y", &cookies, None).await, StatusCode::NOT_FOUND);
    }
}
