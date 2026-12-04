//! Architecture guards, enforced with ArchUnitRust (`archunit`).
//!
//! **Archetype: data service, MEDIA variant.** video-service owns the video
//! metadata (Postgres via sqlx when `videoMetadata.storage` is `"db"`, its
//! schema in `migrations/` applied at startup; or JSON files when it is
//! `"file"`) and presents REST operations on videos. Being a media service it
//! also moves bytes: it fetches source videos over HTTP (one named fetch
//! module), stores them in S3 and transcodes them with AWS Elemental
//! MediaConvert (the named AWS storage/transcoder modules), and probes/remuxes
//! them locally with ffprobe/ffmpeg (the named process modules). No sessions,
//! no user identity, no GraphQL. Controllers and MCP servers enforce different
//! rules; see the `hs-rust-archunit` skill.
//!
//! Layers (arrows point in the allowed dependency direction):
//!
//! ```text
//!   main.rs (composition root: config, backend + pool + migrate!, AppState, server)
//!      │
//!      ├──► routes/** (actix-web REST) ─────┐
//!      ├──► services/sweeper.rs (job) ──────┤
//!      │                                    ▼
//!      │                    helpers/** (media pipeline: process/transcode/playback)
//!      │                                    │
//!      │                                    ▼
//!      │                          state.rs (AppState)
//!      │                                    │
//!      │                                    ▼
//!      │   services/* adapters: s3 · mediaconvert (AWS SDK) · downloader (reqwest)
//!      │                        ffmpeg · ffprobe (process) · cloudfront
//!      │                                    │
//!      ▼                                    ▼
//!   models/** (entities: VideoBackend + db/file impls)     traced.rs · config.rs (leaves)
//! ```
//!
//! Two kinds of rule appear here:
//! * dependency rules on archunit's file graph (`depend_on_files`,
//!   `depend_on_external_modules`, layers, cycles). These see `use`
//!   statements, qualified paths, macros and derives;
//! * source scans via `adhere_to`, for properties the graph can't express
//!   because they sit inside `std` (env access, filesystem writes,
//!   `println!`) or are text (SQL). The scans skip `//` comment lines and
//!   everything from the first inline `#[cfg(test)] mod x {` on.
//!
//! A selector that matches no files fails its rule, so renaming or moving a
//! module surfaces here instead of silently disabling a guard.

use archunit::{assert_passes, pattern, project_files, FileInfo, ImportKind};

/// Production source of a file: drop comment lines (`//`, `///`, `//!`) and
/// everything from the first inline `#[cfg(test)] mod x {` onwards.
fn production_source(file: &FileInfo) -> String {
    // Cut at the first INLINE test module (`#[cfg(test)]` then `mod x {`). A
    // `#[cfg(test)] mod x;` declaration (tests in their own file) must NOT cut the
    // file, or everything after it would escape every scan.
    let c = &file.content;
    let mut cut = c.len();
    let mut from = 0;
    while let Some(i) = c[from..].find("#[cfg(test)]") {
        let at = from + i;
        let rest = c[at + "#[cfg(test)]".len()..].trim_start();
        let decl = rest.lines().next().unwrap_or("");
        let decl = decl
            .trim_start_matches("pub(crate) ")
            .trim_start_matches("pub ");
        if decl.starts_with("mod ") && decl.trim_end().ends_with('{') {
            cut = at;
            break;
        }
        from = at + 1;
    }
    c[..cut]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn contains_none(file: &FileInfo, needles: &[&str]) -> bool {
    let src = production_source(file);
    needles.iter().all(|n| !src.contains(n))
}

/// Like `contains_none`, but a needle only matches at a path boundary: the char
/// before it is not part of an identifier. So `fs::read` matches `fs::read(` and
/// `tokio::fs::read`, but not `notif_prefs::read_all`.
fn contains_no_path(file: &FileInfo, needles: &[&str]) -> bool {
    let src = production_source(file);
    needles.iter().all(|n| {
        src.match_indices(n).all(|(i, _)| {
            src[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    })
}

/// The composition root: the only file allowed to wire everything.
const ROOT: &str = "src/main.rs";
/// The config loader (hs-utils layered config). A leaf of typed sections.
const CONFIG: &str = "src/config.rs";

/// MEDIA variant: the one named fetch module (reqwest, hs-utils traced send).
const FETCH: &str = "src/services/downloader.rs";
/// MEDIA variant: the named AWS modules: S3 storage and the MediaConvert
/// transcoder (submits jobs and reads their state).
const STORAGE: &str = "src/services/s3.rs";
const TRANSCODER: &str = "src/services/mediaconvert.rs";
/// MEDIA variant: the modules that spawn ffmpeg / ffprobe.
const PROCESS: &[&str] = &["src/services/ffmpeg.rs", "src/services/ffprobe.rs"];
/// Background job: the transcode sweep (loop + `transcode-sweep` subcommand).
const SWEEPER: &str = "src/services/sweeper.rs";

/// MEDIA variant: files that stage bytes in per-request scratch temp files
/// (`tempfile` in the OS temp dir, removed after use): the multipart upload,
/// the transcode pipeline, the download target and the ffmpeg remux output.
/// Ephemeral scratch, never state another request reads.
const SCRATCH: &[&str] = &[
    "src/routes/video.rs",
    "src/helpers/transcode.rs",
    "src/services/downloader.rs",
    "src/services/ffmpeg.rs",
];

/// HIK-770: the DEV-ONLY local-disk metadata backend (`videoMetadata.storage:
/// "file"`, JSON files under `videoMetadata.parentPath`). Stateful local storage
/// (factor VI), so it is confined to this one module, wired only by `main.rs`
/// (`dev_local_disk_backend_wired_only_by_root`), and refused at startup unless
/// `videoMetadata.allowLocalDisk` is true (`VideoMetadataConfig::resolve_storage`).
/// Deployed configs run `storage: "db"`, the default.
const DEV_LOCAL_DISK: &str = "src/models/video_file.rs";

// ─── A. Layering (universal) ──────────────────────────────────────────────────
mod layering {
    use super::*;

    /// 12-factor III: config is loaded once at the composition root; typed
    /// sections (`S3Config`, `ResizeConfig`, …) are injected into constructors
    /// and `AppState`. `config.rs` itself depends on nothing in the crate.
    #[test]
    fn config_is_a_leaf() {
        let rule = project_files()
            .in_file(CONFIG)
            .should_not()
            .depend_on_files()
            .in_path("src/**");
        assert_passes!(rule);
    }

    /// HIK-770: the dev-only local-disk backend is reachable only from the
    /// composition root, which selects it solely when
    /// `VideoMetadataConfig::resolve_storage` returns `DevLocalDisk` (that is,
    /// `allowLocalDisk` is set). No route, helper or service may build one.
    #[test]
    fn dev_local_disk_backend_wired_only_by_root() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all([ROOT, "src/models/mod.rs", DEV_LOCAL_DISK]))
            .should_not()
            .depend_on_files()
            .in_path(DEV_LOCAL_DISK);
        assert_passes!(rule);
    }

    /// No dependency cycles. `main.rs` (the composition root, outside every
    /// layer) is excluded; `mod` declarations and `pub use` re-exports are
    /// structural, not dependencies.
    #[test]
    fn no_dependency_cycles() {
        let rule = project_files()
            .in_path(pattern("src/**").except(ROOT))
            .should()
            .have_no_cycles()
            .excluding_dependency_kinds([ImportKind::Mod, ImportKind::PubUse]);
        assert_passes!(rule);
    }
}

// ─── B. External-crate confinement (project-specific) ──────────────────────────
mod crates {
    use super::*;

    /// Server plumbing belongs to the composition root, and route handlers
    /// don't reach for the runtime directly. (tokio's fs/process/time are the
    /// media pipeline's tools in helpers/services/models, so tokio as a whole
    /// is not root-only here.)
    #[test]
    fn runtime_kept_out_of_routes() {
        assert_passes!(project_files()
            .in_path(pattern("src/**").except(ROOT))
            .should_not()
            .depend_on_external_modules()
            .matching("tower_http")
            .matching("tokio_util"));
        assert_passes!(project_files()
            .in_path("src/routes/**")
            .should_not()
            .depend_on_external_modules()
            .matching("tokio"));
    }

    /// hs-utils is wired by main/config; beyond that only the fetch module
    /// (traced send) and traced.rs (client spans) use it.
    #[test]
    fn hs_utils_confined() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all([ROOT, CONFIG, FETCH, "src/traced.rs"]))
            .should_not()
            .depend_on_external_modules()
            .matching("hs_utils");
        assert_passes!(rule);
    }

    /// Multipart parsing is HTTP; it stays with the route handlers.
    #[test]
    fn multipart_confined_to_routes() {
        let rule = project_files()
            .in_path(pattern("src/**").except("src/routes/**"))
            .should_not()
            .depend_on_external_modules()
            .matching("actix_multipart");
        assert_passes!(rule);
    }

    /// MEDIA variant: spawning ffmpeg/ffprobe happens in the named process modules.
    #[test]
    fn process_spawning_confined() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all(PROCESS.to_vec()))
            .should()
            .adhere_to(
                |f: &FileInfo| contains_none(f, &["Command::new", "process::Command"]),
                "spawn external processes only in src/services/{ffmpeg,ffprobe}.rs",
            );
        assert_passes!(rule);
    }
}

// ─── C. Twelve-factor (universal) ────────────────────────────────────────────────
mod twelve_factor {
    use super::*;

    /// III Config: runtime environment access happens only in `config.rs`
    /// (layered config + `__` env overrides) and `main.rs` (argv subcommands).
    #[test]
    fn env_access_only_in_config_and_root() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all([ROOT, CONFIG]))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_no_path(f, &["env::var", "env::vars", "env::var_os", "env::set_var"])
                },
                "read the process environment only in src/config.rs or src/main.rs",
            );
        assert_passes!(rule);
    }

    /// III/IV: backing-service locations (S3/MediaConvert endpoints, CloudFront, DB) come
    /// from config, never literals.
    #[test]
    fn no_hardcoded_urls() {
        for p in [
            "src/routes/**",
            "src/models/**",
            "src/services/**",
            "src/helpers/**",
        ] {
            let rule = project_files().in_path(p).should().adhere_to(
                |f: &FileInfo| {
                    // `"http://x/"` is the dummy base transcode.rs parses a bad
                    // source URL against to recover its extension; not a location.
                    let s = production_source(f).replace("\"http://x/\"", "");
                    [
                        "\"http://",
                        "\"https://",
                        "\"postgres://",
                        "\"postgresql://",
                    ]
                    .iter()
                    .all(|n| !s.contains(n))
                },
                "not hard-code URLs: backing-service locations must come from config",
            );
            assert_passes!(rule);
        }
    }

    /// IV/VI: no in-process caches or embedded stores. sqlx is NOT here: this
    /// is a data service, so sqlx is required and confined to the DB layer by
    /// `data_service::sql_confined_to_models`.
    #[test]
    fn no_embedded_state_or_cache_crates() {
        let rule = project_files()
            .in_path("src/**")
            .should_not()
            .depend_on_external_modules()
            .matching("diesel")
            .matching("sea_orm")
            .matching("postgres")
            .matching("tokio_postgres")
            .matching("rusqlite")
            .matching("sled")
            .matching("redis")
            .matching("neo4rs")
            .matching("mongodb")
            .matching("moka")
            .matching("lru")
            .matching("cached")
            .matching("lazy_static")
            .matching("once_cell");
        assert_passes!(rule);
    }

    /// VI Stateless processes: nothing writes to the local filesystem except
    /// the MEDIA scratch files (`SCRATCH`: per-request temp files, removed
    /// after use) and the dev-only local-disk metadata backend (`DEV_LOCAL_DISK`,
    /// gated by `allowLocalDisk`). Everywhere else even `tempfile` is off limits.
    #[test]
    fn no_filesystem_writes() {
        let mut allowed: Vec<&str> = SCRATCH.to_vec();
        allowed.push(DEV_LOCAL_DISK);
        let rule = project_files()
            .in_path(pattern("src/**").except_all(allowed))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_no_path(
                        f,
                        &[
                            "fs::write",
                            "File::create",
                            "OpenOptions",
                            "create_dir",
                            "fs::remove",
                            "fs::rename",
                            "tempfile",
                            "TempBuilder",
                        ],
                    )
                },
                "not write to the local filesystem (processes must be stateless)",
            );
        assert_passes!(rule);
    }

    /// VI: file reads only while loading config, plus named exceptions: the
    /// scratch files, the storage module (reads the scratch file it uploads),
    /// ffprobe (reads a scratch file's MP4 box headers), the file metadata
    /// backend and CloudFront's `privateKeyFile` (a secret file named by config,
    /// read once at startup).
    #[test]
    fn filesystem_reads_only_in_config() {
        let mut allowed: Vec<&str> = SCRATCH.to_vec();
        allowed.extend([
            CONFIG,
            STORAGE,
            DEV_LOCAL_DISK,
            "src/services/cloudfront.rs",
            "src/services/ffprobe.rs",
        ]);
        let rule = project_files()
            .in_path(pattern("src/**").except_all(allowed))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_no_path(f, &["std::fs", "tokio::fs", "fs::read", "File::open"])
                },
                "read files only in src/config.rs (or a named media/scratch exception)",
            );
        assert_passes!(rule);
    }

    /// VI: no shared mutable globals that could hold per-replica state.
    /// (`static HTML: &str` is immutable and fine.)
    #[test]
    fn no_shared_mutable_globals() {
        let rule = project_files().in_path("src/**").should().adhere_to(
            |f: &FileInfo| {
                let src = production_source(f);
                if src.contains("static mut") || src.contains("thread_local!") {
                    return false;
                }
                !src.lines().any(|l| {
                    let l = l.trim_start();
                    (l.starts_with("static ") || l.starts_with("pub static "))
                        && ["Mutex", "RwLock", "OnceLock", "LazyLock", "HashMap", "RefCell"]
                            .iter()
                            .any(|t| l.contains(t))
                })
            },
            "not hold shared mutable global state (no static mut / thread_local! / static Mutex/RwLock/OnceLock/LazyLock/HashMap)",
        );
        assert_passes!(rule);
    }

    /// VII Port binding: only the composition root binds a listener (via
    /// `hs_utils::server::run`).
    #[test]
    fn only_root_binds_a_port() {
        let rule = project_files()
            .in_path(pattern("src/**").except(ROOT))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_none(
                        f,
                        &[
                            "TcpListener::bind",
                            "HttpServer::new",
                            "hs_utils::server::run",
                            "axum::serve",
                            "UdpSocket::bind",
                        ],
                    )
                },
                "bind network listeners only in src/main.rs",
            );
        assert_passes!(rule);
    }

    /// IX Disposability: `hs_utils::server::run` is actix's `HttpServer` with
    /// its default signal handling (SIGTERM/SIGINT → graceful drain); the OTel
    /// guard is held for all of `run` and flushed under a deadline by
    /// `flush_otel(otel, ..)` after the server (or a one-shot sweep) returns.
    #[test]
    fn server_shuts_down_gracefully() {
        let rule = project_files().in_file(ROOT).should().adhere_to(
            |f: &FileInfo| {
                let src = production_source(f);
                src.contains("hs_utils::server::run(")
                    && src.contains("let otel = hs_utils::otel::init(")
                    && src.contains("flush_otel(otel, cfg.otel.enabled).await")
                    && src.contains("drop(otel)")
            },
            "serve via hs_utils::server::run (graceful SIGTERM drain) and flush the OTel guard on the way out",
        );
        assert_passes!(rule);
    }

    /// XI Logs: library code logs through `tracing`, not ad-hoc prints.
    #[test]
    fn logs_go_to_tracing_not_stdout() {
        let rule = project_files()
            .in_path(pattern("src/**").except(ROOT))
            .should()
            .adhere_to(
                |f: &FileInfo| {
                    contains_none(
                        f,
                        &["println!", "eprintln!", "print!(", "eprint!(", "dbg!("],
                    )
                },
                "log via tracing, not println!/eprintln!/dbg!",
            );
        assert_passes!(rule);
    }

    /// XI Logs: no logging backends that write log files.
    #[test]
    fn no_file_logging_crates() {
        let rule = project_files()
            .in_path("src/**")
            .should_not()
            .depend_on_external_modules()
            .matching("tracing_appender")
            .matching("log4rs")
            .matching("fern")
            .matching("simplelog")
            .matching("flexi_logger");
        assert_passes!(rule);
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// DATA SERVICE (MEDIA variant): manages a database and abstracts the SQL to
// present REST APIs of operations on the entities in it. No sessions, no user
// auth (API key only), no GraphQL. MEDIA: reqwest in one named fetch module and
// the AWS SDK in one named storage module, never in routes/** or models/**.
// ═════════════════════════════════════════════════════════════════════════════
mod data_service {
    use super::*;
    use archunit::project_layers;

    /// Files allowed to use sqlx: the entity models, plus `main.rs` for DB
    /// infrastructure that is not an entity operation (pool, `migrate!`).
    /// Route handlers are never on this list.
    const DB: &[&str] = &["src/main.rs", "src/models/**"];

    /// routes/** and the sweep job → helpers/** (media pipeline) → state.rs →
    /// services adapters → models/config/traced; models/** at the bottom. Never
    /// the reverse: models know nothing about HTTP, S3, MediaConvert or ffmpeg.
    /// (ffprobe returns the `SourceProbe` entity value, so adapters may name models.)
    #[test]
    fn data_service_layers() {
        let adapters = pattern("src/services/**").except_all([SWEEPER, "src/services/mod.rs"]);
        let rule = project_layers()
            .layer("routes")
            .defined_by("src/routes/**")
            .layer("jobs")
            .defined_by(SWEEPER)
            .layer("helpers")
            .defined_by("src/helpers/**")
            .layer("state")
            .defined_by("src/state.rs")
            .layer("adapters")
            .defined_by(adapters)
            .layer("models")
            .defined_by("src/models/**")
            .layer("traced")
            .defined_by("src/traced.rs")
            .layer("config")
            .defined_by(CONFIG)
            .where_layer("routes")
            .may_only_depend_on_layers(&["helpers", "state", "models", "config"])
            .where_layer("jobs")
            .may_only_depend_on_layers(&["helpers", "state", "models", "config"])
            .where_layer("helpers")
            .may_only_depend_on_layers(&["state", "adapters", "models", "config"])
            .where_layer("state")
            .may_only_depend_on_layers(&["adapters", "models", "config"])
            .where_layer("adapters")
            .may_only_depend_on_layers(&["models", "traced", "config"])
            .where_layer("models")
            .may_only_depend_on_layers(&[])
            .where_layer("traced")
            .may_only_depend_on_layers(&[])
            .where_layer("config")
            .may_only_depend_on_layers(&[]);
        assert_passes!(rule);
    }

    /// The database is abstracted in models/**. Only that layer and main.rs
    /// (pool and `migrate!`) use the driver.
    #[test]
    fn sql_confined_to_models() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all(DB.to_vec()))
            .should_not()
            .depend_on_external_modules()
            .matching("sqlx");
        assert_passes!(rule);
    }

    /// Route handlers hold no SQL text. They call entity operations.
    #[test]
    fn no_sql_in_routes() {
        let rule = project_files().in_path("src/routes/**").should().adhere_to(
            |f: &FileInfo| {
                contains_none(
                    f,
                    &[
                        "SELECT ",
                        "INSERT INTO",
                        "UPDATE ",
                        "DELETE FROM",
                        "query_as",
                        "sqlx::",
                        "PgPool",
                    ],
                )
            },
            "keep SQL in models/**; routes call entity operations",
        );
        assert_passes!(rule);
    }

    /// Entities and operations are HTTP-agnostic. REST lives in routes/** and main.rs.
    #[test]
    fn rest_confined_to_routes() {
        let rule = project_files()
            .in_path(pattern("src/**").except_all([ROOT, "src/routes/**"]))
            .should_not()
            .depend_on_external_modules()
            .matching("actix_web");
        assert_passes!(rule);
    }

    /// No sessions, no user identity, no GraphQL, no axum, no MCP: that's the
    /// controller's and MCP servers' job. Callers authenticate with an API key.
    #[test]
    fn no_sessions_auth_or_graphql() {
        assert_passes!(project_files()
            .in_path("src/**")
            .should_not()
            .depend_on_external_modules()
            .matching("async_graphql")
            .matching("async_graphql_actix_web")
            .matching("axum")
            .matching("rmcp")
            .matching("jsonwebtoken")
            .matching("actix_session"));
        assert_passes!(project_files().in_path("src/**").should().adhere_to(
            |f: &FileInfo| contains_none(
                f,
                &[
                    "session_store",
                    "SessionStore",
                    "kratos",
                    "Kratos",
                    "hydra",
                    "Hydra"
                ]
            ),
            "not manage sessions or user identity (API-key auth only)",
        ));
    }

    /// MEDIA variant: outbound HTTP (fetching source videos and signed
    /// URLs) lives in the one named fetch module, never in routes/**,
    /// models/** or the pipeline.
    #[test]
    fn outbound_http_confined_to_fetch_module() {
        let rule = project_files()
            .in_path(pattern("src/**").except(FETCH))
            .should_not()
            .depend_on_external_modules()
            .matching("reqwest")
            .matching("hyper")
            .matching("awc");
        assert_passes!(rule);
    }

    /// MEDIA variant: object storage (AWS SDK S3) lives in the one named
    /// storage module, the MediaConvert SDK in the one named transcoder module.
    #[test]
    fn object_storage_confined_to_storage_module() {
        assert_passes!(project_files()
            .in_path(pattern("src/**").except(STORAGE))
            .should_not()
            .depend_on_external_modules()
            .matching("aws_sdk_s3"));
        assert_passes!(project_files()
            .in_path(pattern("src/**").except(TRANSCODER))
            .should_not()
            .depend_on_external_modules()
            .matching("aws_sdk_mediaconvert"));
        assert_passes!(project_files()
            .in_path(pattern("src/**").except_all([STORAGE, TRANSCODER]))
            .should_not()
            .depend_on_external_modules()
            .matching("aws_config")
            .matching("aws_credential_types")
            .matching("aws_smithy_*"));
    }

    /// The service owns its schema: migrations are applied at startup (when
    /// the db metadata backend is selected).
    #[test]
    fn owns_its_schema() {
        let rule = project_files().in_file(ROOT).should().adhere_to(
            |f: &FileInfo| production_source(f).contains("sqlx::migrate!("),
            "apply its own migrations at startup (sqlx::migrate!)",
        );
        assert_passes!(rule);
    }
}

// ─── D. Observability contract (universal + data service) ─────────────────────
// OpenTelemetry emission is default, by-design behaviour, enforced at build
// time. Whether spans are EXPORTED is config (`otel__enabled`); the
// instrumentation is always compiled in. These are source scans (archunit sees
// `tracing` only as a crate), so each one names the exact idiom it accepts.

/// For each function definition matched by `is_fn` in `src`, the attribute block
/// directly above it (attributes + doc comments, possibly multi-line). Returns
/// the signatures whose block does not satisfy `ok`.
fn fns_missing_attr(
    src: &str,
    is_fn: impl Fn(&str) -> bool,
    ok: impl Fn(&str) -> bool,
) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let mut missing = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if !is_fn(t) {
            continue;
        }
        // Walk up over the attribute block: stop at a blank line, or at the end
        // of the previous item (`}` / `;` / `{` on its own).
        let mut block = String::new();
        let mut j = i;
        while j > 0 {
            j -= 1;
            let p = lines[j].trim();
            if p.is_empty()
                || p == "}"
                || p.ends_with(';')
                || p.ends_with('{') && !p.starts_with("#[")
            {
                break;
            }
            block.insert_str(0, p);
            block.insert(0, '\n');
        }
        if !ok(&block) {
            missing.push(t.chars().take(90).collect());
        }
    }
    missing
}

fn is_pub_async_fn(t: &str) -> bool {
    t.starts_with("pub async fn ") || t.starts_with("pub(crate) async fn ")
}

/// The entity operations are `VideoBackend` trait-impl methods (`async fn`
/// inside `#[async_trait] impl VideoBackend for …`), which carry no `pub`.
fn is_async_fn(t: &str) -> bool {
    is_pub_async_fn(t) || t.starts_with("async fn ")
}

/// An instrument attribute whose span name starts with `prefix`
/// (`#[tracing::instrument(..., name = "db.video.get", ...)]` or `#[instrument(...)]`).
fn has_named_span(block: &str, prefix: &str) -> bool {
    (block.contains("#[tracing::instrument(") || block.contains("#[instrument("))
        && block.contains(&format!("name = \"{prefix}"))
}

mod observability {
    use super::*;

    /// Files that make outbound HTTP calls (the MEDIA fetch module).
    const HTTP_OUT: &[&str] = &[FETCH];

    /// The DB layer's entity-operation implementations: the Postgres backend
    /// (`db.system.name = "postgresql"`) and the dev-only local-disk backend
    /// (`"filesystem"`). models/video.rs is the trait (no-op defaults).
    const DB_LAYER: &[(&str, &str)] = &[
        ("src/models/video_db.rs", "postgresql"),
        (DEV_LOCAL_DISK, "filesystem"),
    ];

    /// MEDIA: the core processing entry points, each a `video.*` span (the
    /// sweep job keeps its existing `transcode_sweep.*` names): the
    /// upload/ingest/submit/reconcile pipeline, ffmpeg and ffprobe, the sweep.
    const MEDIA_CORE: &[&str] = &[
        "src/helpers/transcode.rs",
        "src/services/ffmpeg.rs",
        "src/services/ffprobe.rs",
        SWEEPER,
    ];

    /// Observability: the composition root initialises the hs-utils OTel
    /// pipeline (subscriber + exporters) before building anything that emits spans.
    #[test]
    fn otel_initialised_at_startup() {
        let rule = project_files().in_file(ROOT).should().adhere_to(
            |f: &FileInfo| production_source(f).contains("otel::init("),
            "initialise OpenTelemetry at startup via hs_utils::otel::init",
        );
        assert_passes!(rule);
    }

    /// Observability: every inbound HTTP request gets a server span named by
    /// route template, continuing the caller's trace (`actix_trace()`).
    #[test]
    fn inbound_requests_are_traced() {
        let rule = project_files().in_file(ROOT).should().adhere_to(
            |f: &FileInfo| production_source(f).contains(".wrap(hs_utils::otel::actix_trace())"),
            "install .wrap(hs_utils::otel::actix_trace()) on the App",
        );
        assert_passes!(rule);
    }

    /// Observability: outbound HTTP goes through hs-utils' traced send
    /// (`.send_traced()` / `.send_traced_opaque()`), never a bare
    /// `RequestBuilder::send()`, so each fetch is a client span carrying
    /// `traceparent` (opaque: origin only, the signed query never lands on it).
    #[test]
    fn outbound_http_is_traced() {
        for p in HTTP_OUT {
            let rule = project_files().in_path(*p).should().adhere_to(
                |f: &FileInfo| {
                    let s = production_source(f);
                    !s.contains(".send().await") && s.contains(".send_traced")
                },
                "send outbound requests with hs-utils traced send (.send_traced() / .send_traced_opaque()), not .send()",
            );
            assert_passes!(rule);
        }
    }

    /// Observability: AWS SDK calls (S3, MediaConvert) are client spans. Every
    /// SDK `.send()` in those modules is immediately
    /// `.traced(crate::traced::<s3|mediaconvert>(..))` (traced.rs wraps
    /// `hs_utils::telemetry::client_span` and records the outcome), so each
    /// upload, job submission and status poll shows its duration and result.
    #[test]
    fn other_backend_calls_are_traced() {
        for (file, idiom) in [
            (STORAGE, ".send().traced(crate::traced::s3("),
            (TRANSCODER, ".send().traced(crate::traced::mediaconvert("),
        ] {
            let rule = project_files().in_file(file).should().adhere_to(
                move |f: &FileInfo| {
                    let s: String = production_source(f).split_whitespace().collect();
                    let sends = s.matches(".send()").count();
                    sends > 0 && sends == s.matches(idiom).count()
                },
                "follow every AWS SDK .send() with .traced(crate::traced::..(..)) (a client span)",
            );
            assert_passes!(rule);
        }
        let rule = project_files().in_file("src/traced.rs").should().adhere_to(
            |f: &FileInfo| {
                production_source(f)
                    .matches("hs_utils::telemetry::client_span(")
                    .count()
                    >= 2
            },
            "build the S3 and MediaConvert spans with hs_utils::telemetry::client_span",
        );
        assert_passes!(rule);
    }

    /// Observability: spawned background work keeps its trace. Every
    /// `tokio::spawn(` / `task::spawn(` attaches a span to its future (the file has
    /// at least as many `.instrument(..)` / `.in_current_span()` calls as spawns);
    /// an `#[instrument]` attribute elsewhere does not excuse a bare spawn. (The
    /// sweep loop is `.in_current_span()`; its submit/reconcile batches are spans.)
    #[test]
    fn background_tasks_are_instrumented() {
        let rule = project_files().in_path("src/**").should().adhere_to(
            |f: &FileInfo| {
                let s = production_source(f);
                let spawns = s.matches("tokio::spawn(").count() + s.matches("task::spawn(").count();
                s.matches(".instrument(").count() + s.matches(".in_current_span()").count() >= spawns
            },
            "instrument spawned tasks (.instrument(span) / .in_current_span() on each spawned future)",
        );
        assert_passes!(rule);
    }

    /// Observability: config.json declares the OTel block with a service name,
    /// so the env overlay (`otel__enabled`, endpoint) only has to switch export on.
    #[test]
    fn otel_config_is_declared() {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.json"))
            .expect("config.json");
        let cfg: serde_json::Value = serde_json::from_str(&raw).expect("config.json parses");
        let otel = cfg.get("otel").expect("config.json has an `otel` block");
        assert!(
            otel.get("serviceName")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "config.json otel.serviceName must be set"
        );
    }

    /// Observability (data service): every entity operation is a span named
    /// `db.<entity>.<op>` carrying `db.system.name`, so a slow query or a
    /// failing operation is visible per entity in the trace.
    #[test]
    fn every_entity_operation_is_a_db_span() {
        for (p, _) in DB_LAYER {
            let rule = project_files().in_file(*p).should().adhere_to(
                |f: &FileInfo| {
                    let system = DB_LAYER.iter().find(|(p, _)| *p == f.path).map(|(_, s)| *s).unwrap_or("?");
                    let s = production_source(f);
                    let missing = fns_missing_attr(&s, is_async_fn, |b| {
                        has_named_span(b, "db.video.") && b.contains(&format!("db.system.name = \"{system}\""))
                    });
                    for m in &missing {
                        eprintln!("{}: missing db span on `{m}`", f.path);
                    }
                    missing.is_empty()
                },
                "give every async entity operation #[tracing::instrument(skip_all, name = \"db.video.<op>\", fields(db.system.name = \"..\"))]",
            );
            assert_passes!(rule);
        }
    }

    /// Observability (MEDIA): every core processing entry point (pipeline,
    /// ffmpeg, ffprobe, the sweep job) is a `video.*` / `transcode_sweep.*`
    /// span, so an upload's or a sweep's work nests under one named unit.
    #[test]
    fn media_processing_is_spans() {
        for p in MEDIA_CORE {
            let rule = project_files().in_file(*p).should().adhere_to(
                |f: &FileInfo| {
                    let s = production_source(f);
                    let missing = fns_missing_attr(&s, is_pub_async_fn, |b| {
                        has_named_span(b, "video.") || has_named_span(b, "transcode_sweep.")
                    });
                    for m in &missing {
                        eprintln!("{}: missing video.* span on `{m}`", f.path);
                    }
                    missing.is_empty()
                },
                "give every pub async media processing entry point #[tracing::instrument(skip_all, name = \"video.<step>\")]",
            );
            assert_passes!(rule);
        }
    }
}
