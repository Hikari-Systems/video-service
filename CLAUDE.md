# CLAUDE.md — video-service-rs

Guidance for AI assistants working on this codebase.

---

## What this service does

Accepts video uploads, stores them in S3, transcodes them to multiple renditions via
**AWS Elemental MediaConvert**, and serves signed CloudFront URLs (and, for HLS,
signed cookies) for delivery. Metadata lives in PostgreSQL; a dev-only JSON-file backend exists for local runs
(refused unless `videoMetadata.allowLocalDisk` is true). `/api` is guarded by
`X-Api-Key` (`server.apiKey`; empty = open with a warning) except the two
browser-facing routes, the HLS cookie route and the `r/` redirect.

It is deliberately built to the same shape as `image-service-rs`: same config
layering, same `AppState`/backend split, same route conventions, same Docker and CI
setup. **Read that service first** — most of the structure here is its structure, and
the interesting parts of this repo are precisely the places where video forced a
difference.

---

## Codebase map

```
src/
  main.rs                  — startup: config, backend, migrations, sweep, server bind
  config.rs                — AppConfig + sub-structs; 3-layer loader (no `config` crate)
  state.rs                 — AppState (concrete struct; only the backend is dyn)
  routes/
    video.rs               — upload, url ingest, get, redirect, signed URL, status, cookies, transcode
    category.rs            — GET /api/category/list
  models/
    video.rs               — VideoRecord, Rendition, SourceProbe, TranscodeJob, VideoBackend trait
    video_db.rs            — PostgreSQL backend; both exclusive claim queries
    video_file.rs          — DEV-ONLY local-disk backend (allowLocalDisk); deliberately cannot claim
  services/
    s3.rs                  — S3Service: single-shot under 64 MiB, multipart above
    cloudfront.rs          — signed URLs (canned) and signed cookies (custom policy)
    ffprobe.rs             — the probe, and the MP4 box walk that finds the index
    ffmpeg.rs              — the faststart remux. The ONLY local video work.
    mediaconvert.rs        — job building, submission, polling
    downloader.rs          — streaming fetch for URL ingest
    sweeper.rs             — reconcile + submit passes
  helpers/
    playback.rs            — the CHECKED fallback chain. Start here.
    transcode.rs           — selection parsing, upload pipeline, job orchestration
```

---

## The three things that are not like image-service

Everything unusual in this repo traces back to one of these. If a change seems to be
fighting the design, check which one it is fighting.

### 1. Transcoding is remote and asynchronous

`transcode_image` returns when the file exists. `submit_jobs` returns when AWS has
*accepted* a job. Nothing in this service waits for a transcode.

Consequence: **`services/sweeper.rs` is load-bearing, not a convenience.** With the
sweep off, jobs are submitted and their outputs never recorded. `main.rs` warns at
startup when MediaConvert is configured and the sweep is not.

### 2. An upload is not necessarily playable

The image service's fallback chain redirects blindly because every rung renders.
Here, two independent things can stop an upload playing, and they need different
answers:

* **Codecs/container the browser cannot decode** (ProRes, MKV, AVI, HEVC outside
  Safari) — nothing local helps.
* **`moov` index at the tail of the file** — the default for most phone and camera
  muxers. Entirely decodable, and it will not start until the player has pulled the
  whole file. Looks like a hang, not an error.

`SourceProbe` splits these into `codecsPlayable` (can a stream copy rescue it?) and
`browserPlayable` (container too), with `faststart` separate again.
`directly_servable()` and `remuxable()` are the two questions callers actually ask.

### 3. A job's outputs are released together

MediaConvert does not release outputs incrementally. "Small one first" is a **second
job**, not an early output — hence `transcode.proxyRendition` and the two-job split
in `submit_jobs`.

---

## Critical implementation decisions

### The fallback chain is checked, never blind (`helpers/playback.rs`)
`resolve()` returns `Result<Playable, NotReady>`. Every rung it returns is something
established to play — MediaConvert produced it, or the probe cleared it. When nothing
qualifies, routes return **202 with a status body**, not a redirect.

**Never add a rung that has not been checked.** Handing a client a URL to an
unplayable file is strictly worse than telling it to wait: it cannot tell "broken"
from "not finished", so it stops polling and shows an error for something that would
have worked in ninety seconds.

### `original` is immune to the selection, unlike image-service
`RenditionSelection::wants(ORIGINAL_KEY)` returns true unless `defer` names it — it
ignores both the allowlist and `transcode.processing`.

This is not an oversight and must not be "fixed" back to symmetry. The shipped
default is `processing: "deferred"`; honouring that for the original meant every
upload landed unplayable **and stayed that way**, because nothing ever comes back for
it — the sweep submits MediaConvert jobs, it does not run remuxes. Caught by an
end-to-end test, not by a unit test, which is worth remembering.

### An already-progressive upload is not copied
`prepare_original` returns `None` when `probe.directly_servable()`. The image service
copies its source to an `-original` key in that case; here the playback chain's
rung 4 serves the raw upload directly, so a copy would duplicate every already-good
upload in S3 for no benefit. Invisible on photos, a bill on video.

The consequence to remember: `originalS3Path` being absent does **not** mean the
video is unplayable. Check `playback.ready` — it will say `source`.

### The probe runs before the S3 upload
Order matters. The stored object's content type comes from
`mime_for_container(probe.container)`, not from the multipart part, because an
uploader that sets no part type leaves `application/octet-stream` — and for a source
served directly, that is what a browser is handed and may refuse to play.

### A failed remux is not retried
If ffmpeg is missing or the remux fails, `originalS3Path` stays unset and the video
depends on MediaConvert to become playable. Deliberate: retrying would mean pulling
the source back down to a node, which is the work this design moved off the nodes in
the first place. The failure is logged with the probe result; MediaConvert still
produces renditions, so the video does become playable, just later.

### `playable_by_extension` must agree with `ffprobe::PLAYABLE_CONTAINER`
Both exclude `.mov`, and for the same reason — the codecs are usually fine but
Firefox will not reliably open the container, so a MOV is remuxed rather than served.
These are two lists that must not drift; there is a test pinning them together
(`the_extension_fallback_agrees_with_the_probe_about_mov`). This has already been a
bug once.

### The MP4 box walk is in Rust, not ffprobe (`services/ffprobe.rs`)
`mp4_faststart` reads the top-level box headers directly. ffprobe will happily open a
tail-indexed file without ever mentioning that it had to seek to the end to do it, so
it cannot answer the question. The walk handles both escapes — size 1 (64-bit length)
and size 0 (extends to EOF) — and errors rather than looping on a box smaller than
its own header.

Verified against real ffmpeg output, not just hand-built boxes: see
`real_ffmpeg_output_matches_the_faststart_detector`. Those tests skip when ffmpeg is
absent rather than failing.

### The remux never encodes (`services/ffmpeg.rs`)
`-c copy -movflags +faststart`, with `-map 0:v:0 -map 0:a:0?`. The `?` is required or
every silent clip fails. There is a test asserting no encoder flag ever appears in
that command line — if a change makes it necessary to encode locally, that is a
design change, not a flag change.

### Output keys are computed, not read back (`helpers/transcode.rs`)
`output_key()` reproduces exactly what MediaConvert's `<destination><input
basename><nameModifier><ext>` naming produces. The reconcile confirms each key with a
HEAD before recording it — a rendition recorded but absent would be a signed URL to a
404, which is the one failure the playback chain cannot detect or fall back from.

### FILE_GROUP and HLS_GROUP need different destinations
FILE_GROUP takes `s3://bucket/` and appends the input basename. HLS_GROUP takes the
literal shared prefix. `SubmitRequest` carries both. Each HLS rendition needs its
**own** group — a group emits one master manifest, so two in a group collide.

### Renditions merge, they do not replace
The proxy job and the ladder job finish minutes apart, each writing only what it
produced. `merge_rendition` / `merge_job` fold by key. A wholesale write would have
the second completion erase the rendition the viewer is already watching.

### The category lookup is case-insensitive (`config.rs`)
Categories are lower-cased everywhere in the pipeline; config keys are
case-preserving by design. A `renditionSets` entry written `shortClip` would
otherwise never match, silently fall back to the global list, and leave the sweep
judging that category against the wrong count. This has already been a bug once.

### The sweep's completeness test excludes `original`
Deliberately. A source no browser can decode legitimately has **no playable original,
ever**; requiring one would re-claim every ProRes upload forever, and each re-claim
is a duplicate MediaConvert job. Only rendition count is compared.

### The submit lease and the poll interval are different durations
`leaseSeconds` (900) guards a submission; `pollSeconds` (30) is how often an in-flight
job is polled. They were the same value once, and the result was a transcode that
finished in ~4 seconds sitting unrecorded for 15 minutes — the renditions were in S3
and the API said `pending`. Do not re-merge them.

### An upload takes the submit lease in its FIRST write
`process_video` sets `avoid_transcode_until` on the same upsert that first makes the
row visible, and `append_jobs` releases it. Skipping this leaves a window between
"row has a source" and "row has jobs" in which the sweep sees an untouched video and
submits duplicate jobs. Measured against real MediaConvert: a two-rendition upload
produced **four** jobs. Neither the unit tests nor the MinIO end-to-end run caught
it — only real AWS did.

### `submit_jobs` appends, it does not upsert
`append_jobs` is a single `jobs = jobs || $2` statement. A whole-record write there
would erase a rendition a concurrent reconcile had just recorded, and would lose one
of two concurrent submitters' job ids — leaving MediaConvert jobs running, billing,
and untracked. `POST /api/video/{id}/transcode` holds no lease, so this is a live
path, not a theoretical one.

### `claim_for_*` are the only things standing between us and double billing
Both use `UPDATE … FOR UPDATE SKIP LOCKED` with the lease written in the same
statement as the selection. The file backend does **not** override them — the trait
defaults return empty — because a claim that is merely probably exclusive is worse
than none.

The reconcile claim uses `jobs @> '[{"status":"PROGRESSING"}]'` containment rather
than a `jsonb_array_elements` subquery, specifically so the GIN index can serve it.
The subquery form is correct and unindexable.

### S3 uploads split at 64 MiB (`services/s3.rs`)
Under it, read into memory and `PutObject` — the proven image-service path, which
avoids the `ByteStream::from_path` streaming-checksum deadlock. Over it, multipart
with 16 MiB parts read sequentially. Do not "simplify" this back to a single read: a
couple of concurrent video uploads doing that would OOM the node.

### Config loading, AppState, route order, sqlx queries
Unchanged from image-service, and unchanged for the same reasons:
- **Do not use the `config` crate** — it lowercases keys and breaks camelCase.
- `AppState` is a concrete struct; only the backend is `dyn`.
- Routes register directly on `ServiceConfig`, never inside `web::scope("")`.
- Literal-segment routes register **before** `{id}`/`{category}` wildcards.
- sqlx **runtime** queries (`query_as::<_, Row>`), never the compile-time macros,
  which need `DATABASE_URL` at build time.
- `static/index.html` is embedded with `include_str!`, not served by `actix-files`.
- reqwest is `rustls-tls` only, no OpenSSL.

---

## Building and testing

There is no local Rust toolchain. Build in a container, and note that bind mounts do
not work in this environment — push source with `docker cp`:

```bash
docker run -d --name vsbuild -w /build rust:1-bookworm sleep infinity
docker cp Cargo.toml vsbuild:/build/ && docker cp src vsbuild:/build/src
docker cp config.json vsbuild:/build/ && docker cp static vsbuild:/build/static
docker cp migrations vsbuild:/build/migrations
docker exec vsbuild bash -c 'cd /build && cargo test'
```

Use `bash -c`, not `bash -lc` — the login profile drops `/usr/local/cargo/bin` from
`PATH`.

Install ffmpeg in the container (`apt-get install -y ffmpeg`) to exercise the
real-binary tests; without it they skip.

Where a toolchain is available:

```
cargo test
cargo test --test architecture   # architecture guards only
cargo clippy --all-targets --all-features -- -D warnings
```

The Dockerfile's stub layer also runs `cargo test --release --locked --no-run`
(caches archunit), touches every `src/**/*.rs` after the COPY (COPY keeps old
mtimes; without the touch cargo ships the stub), and runs
`cargo test --release --locked --test architecture` after the real build.

## Architecture guards

**Archetype: data service, MEDIA variant.** It owns the video metadata
(Postgres via sqlx when `videoMetadata.storage` is `"db"`, schema in
`migrations/` applied at startup with `sqlx::migrate!`; JSON files when it is
`"file"`) and presents REST operations on videos. As a media service it also
moves bytes: one named fetch module, named AWS modules (S3 storage,
MediaConvert transcoder) and named process modules (ffmpeg, ffprobe). No
sessions, no user identity (API-key auth only), no GraphQL. Controllers and MCP
servers enforce different rules; see the `hs-rust-archunit` skill.

`tests/architecture.rs` uses ArchUnitRust (`archunit` dev-dependency). The
Dockerfile runs it, so a violation fails the image build. It enforces:

- **Layers:** `routes/**` (actix-web REST) and `services/sweeper.rs` (the
  transcode sweep job) → `helpers/**` (media pipeline: transcode, playback) →
  `state.rs` → `services/*` adapters (s3, mediaconvert, downloader, ffmpeg,
  ffprobe, cloudfront) → `models/**`/`traced.rs`/`config.rs`; `models/**`
  (entities: `VideoBackend` + db/file impls, `VideoDescriptor`,
  `PlaybackStatus`) depends on nothing. `config.rs` is a leaf of typed sections
  injected via constructors/`AppState`. `main.rs` is the composition root and
  sits outside every layer. No cycles.
- **Crate confinement:** sqlx only in `models/**` and `main.rs`; routes hold no
  SQL text. actix-web only in `routes/**` and `main.rs`; actix-multipart only in
  `routes/**`. MEDIA variant: reqwest only in `services/downloader.rs` (the fetch
  module); `aws_sdk_s3` only in `services/s3.rs`, `aws_sdk_mediaconvert` only in
  `services/mediaconvert.rs` (AWS credential/config crates only in those two);
  process spawning only in `services/{ffmpeg,ffprobe}.rs`. hs_utils only in
  `main.rs`, `config.rs`, `traced.rs` and the fetch module. No tokio in routes.
  Banned: axum, async-graphql, rmcp, session/identity (Kratos/Hydra, session
  stores, JWT), other DB/cache crates.
- **12-factor:** env access only in `config.rs`/`main.rs`. No hard-coded URLs in
  routes/models/services/helpers. No shared mutable statics. Only `main.rs`
  binds a port (`hs_utils::server::run`, actix's graceful SIGTERM drain) and
  the OTel guard is flushed under a deadline by `flush_otel`. No `println!`
  outside `main.rs`. No file-logging crates. Filesystem: writes only in the
  MEDIA scratch files (per-request temp files: `routes/video.rs`,
  `helpers/transcode.rs`, `services/{downloader,ffmpeg}.rs`) and the dev-only local-disk
  metadata backend; reads additionally in `config.rs`, `services/s3.rs` (uploads
  a scratch file), `services/ffprobe.rs` (MP4 box headers) and
  `services/cloudfront.rs` (`privateKeyFile`).
- **Dev-only local disk (HIK-770):** `models/video_file.rs`, the
  `videoMetadata.storage: "file"` backend, is the one module allowed to keep
  metadata on local disk. `VideoMetadataConfig::resolve_storage` refuses it at
  startup unless `videoMetadata.allowLocalDisk` is true (unknown values are
  refused too, never a fallback to disk), the default storage is `"db"`, and
  `dev_local_disk_backend_wired_only_by_root` keeps its construction in
  `main.rs`. ffmpeg/upload temp files are not storage: they are the per-request
  `SCRATCH` files (OS temp dir, removed after use).
- **API key (HIK-760):** `main.rs::configure_app` mounts `routes::configure`
  under `web::scope("/api").wrap(hs_utils::middleware::ApiKey(..))`; route paths
  inside it are relative (`/video/{id}`). `routes::configure_public` holds the
  routes registered at full path before that scope, outside the key check:
  `GET /api/video/{id}/cookies/{rendition}` and `GET /api/video/r/{id}/{rendition}`.
- **Observability contract:** `hs_utils::otel::init` at startup; every request
  is a server span (`.wrap(hs_utils::otel::actix_trace())`); outbound fetches
  use `.send_traced_opaque()`; every AWS SDK `.send()` is
  `.traced(crate::traced::s3(..) / mediaconvert(..))` (a `client_span`); every
  entity operation is a `db.video.<op>` span (`db.system.name` `postgresql` /
  `filesystem`); the media pipeline entry points are named spans
  (`video.process`, `video.prepare_original`, `video.submit_jobs`,
  `video.reconcile_job`, `video.ingest_from_url`, `video.ffmpeg.remux_faststart`,
  `video.ffprobe.probe`, `video.probe.mp4_faststart`,
  `transcode_sweep.run_once` / `.submit` / `.reconcile`); each spawned task is
  `.instrument`ed or `.in_current_span()`; `config.json` declares `otel.serviceName`.

If a change trips a guard, fix the design rather than the test. Loosen a rule only
as a deliberate, reviewed decision.

---

## Adding a rendition

1. Add an entry under `transcode` in `config.json` with `width`, `height`, `bitrate`.
2. Add its name to `transcode.renditionKeys` (or a `renditionSets` entry).
3. Optionally add it to `transcode.fallbackOrder` — omitting it is safe, it is
   appended in category order rather than becoming unreachable.

No code changes: `TranscodeConfig` captures named renditions via `#[serde(flatten)]`.

Existing videos become incomplete and the sweep picks them up on its next pass. That
is a MediaConvert job per existing video — intended, and worth being deliberate about
on a large table.

---

## Common gotchas

- Config keys are **case-sensitive**. `bucketname` is not `bucketName`.
- `original` and `transcodeSweep` are reserved. Never put them in `renditionKeys`.
- Put real credentials in `/sandbox/config.json`, never in the baked-in `config.json`.
- `mediaconvert.proxyPriority` must be **higher** than `priority`, or splitting the
  submission buys nothing.
- The sweep does nothing on the file backend, by design. `main.rs` says so at startup.
- A `202` is a normal answer from the playback routes, not an error. Clients that
  treat it as one will show failures for videos that are merely still transcoding.
- `verified: false` on a resolved URL means the rung was picked on the file extension
  because no probe was stored — ffprobe was missing or failed. Check the logs; the
  service degrades rather than refusing uploads.
- An absent `originalS3Path` is normal for an already-progressive upload. It is only
  a problem when `playback.ready` is also empty.
- Database migrations run automatically when `videoMetadata.storage = "db"`.

---

## Instrumented calls (hs-utils otel)

Traces and metrics come from hs-utils' `otel` module; this repo is on v0.37.2. All of it is inert until
`otel.enabled` is set, so it can land before a Collector or Honeycomb key exists.

What this repo does with it:
- **URL ingest** (`services/downloader.rs`) fetches a caller-supplied URL, often presigned, so it uses
  `.send_traced_opaque()` and `reqwest::Error::without_url`, and every log line names the URL by
  `url_origin()` only. Do the same for any new call to a URL that might carry a signature, CloudFront-signed
  ones included.
- **S3 and MediaConvert** calls get client spans through `src/traced.rs` (`.traced(crate::traced::s3(op,
  bucket))`). The span names the bucket, never the key.
- **The sweep** is a poll loop: its claim queries are `level = "debug"` db spans, and the work a non-empty
  claim does runs under an info `transcode_sweep.reconcile` / `transcode_sweep.submit` span. Any new
  per-interval call there goes at debug (`send_traced_at(Level::DEBUG)` for reqwest).

The full reference is hs-utils' `CLAUDE.md`.

**Startup.**
- `let _otel = hs_utils::otel::init(&log_level, &cfg.otel)?;` replaces `logging::init`, with the same level
  string. Call it inside the runtime and hold `_otel` for the whole of `main`; dropping it flushes the
  exporters.
- Add `#[serde(default)] pub otel: hs_utils::otel::OtelConfig` to the config, and ship
  `"otel": { "enabled": "false", "serviceName": "video-service" }` in `config.json`.
- `.wrap(hs_utils::otel::actix_trace())` on the `App`, in place of `.wrap(hs_utils::middleware::timing())`
  (feature `otel-actix`). It names spans by route template and adopts the caller's `traceparent`.
- **A path segment that is a credential** (`/hooks/{token}`, a magic-link token): install a redactor before
  serving, `hs_utils::otel::set_path_redactor(redact_fn)`. The layer records the concrete `url.path` otherwise.
  Replacing a hand-rolled `TraceLayer` that redacted paths means moving its redaction here.

**Outbound HTTP: `.send_traced()`, never `.send()`.**
```rust
use hs_utils::http_client::SendTraced as _;
let resp = state.http.get(&url).header("X-Api-Key", &key).send_traced().await?;
```
- It records the call as a client span with status and duration, with query values redacted.
- With `otel`, it sends `traceparent`, so the service on the other end continues this trace. A bare `.send()` is
  a call no trace can see, and starts an unconnected trace on the far side.
- **A URL that is its own credential** uses `.send_traced_opaque()`, which records only `scheme://host:port`.
  That covers Slack and Discord webhooks, a user-supplied target, and an MCP server URL with a key in it.
- Needs the hs-utils feature `http-client`.
- Once every call is converted, add a `clippy.toml` so new code can't drop out of the trace:
```toml
disallowed-methods = [
    { path = "reqwest::RequestBuilder::send", reason = "use .send_traced() (hs_utils::http_client::SendTraced) so the call is traced and carries traceparent" },
]
```

**Queries.**
- sqlx already logs each statement (target `sqlx::query`, SQL text without bind values).
- For a span per repository call, use `#[tracing::instrument(skip_all, name = "db.<operation>",
  fields(db.system.name = "postgresql"))]`.
- `db.slowqueryms` sets the slow-statement warning (default 1000).

**Name operations, never data.**
- Span names, `client_span`'s system and operation, and metric labels are constants from code.
- No ids, emails, keys, tokens or SQL literals: spans go to a third-party store, and every distinct value is a
  new series there.
- If you need a value, record it as a field in the handler, where a reviewer can see it.

**Metrics need no extra code.** `otel::init` and the layers above report:
- request durations and in-flight requests, by route;
- outbound latency, by host;
- DB pool use;
- process and container CPU, memory, I/O and pressure stall (the container's iowait).

Set `otel__metricsEnabled: "false"` to keep traces only.
