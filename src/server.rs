//! Painel de configuração em http://127.0.0.1:<porta> (só acessível localmente).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::clips::{self, ClipSummary, LABELS};
use crate::config::Config;
use crate::devices::{self, DevicesReport};
use crate::shared::{Command, Shared, Status};

type St = State<Arc<Shared>>;

pub async fn serve(shared: Arc<Shared>, port: u16) -> Result<()> {
    let app = Router::new()
        .route("/", get(index))
        .route("/vendor/bootstrap.min.css", get(vendor_bootstrap_css))
        .route("/vendor/bootstrap.bundle.min.js", get(vendor_bootstrap_js))
        .route("/vendor/bootstrap-icons.min.css", get(vendor_icons_css))
        .route("/vendor/fonts/bootstrap-icons.woff2", get(vendor_icons_woff2))
        .route("/vendor/fonts/bootstrap-icons.woff", get(vendor_icons_woff))
        .route("/api/status", get(status))
        .route("/api/spectrum", get(spectrum))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/devices", get(get_devices))
        .route("/api/calibrate", post(calibrate))
        .route("/api/record", post(record))
        .route("/api/clips", get(list_clips))
        .route("/api/clips/{id}", get(clip_meta).delete(delete_clip))
        .route("/api/clips/{id}/audio", get(clip_audio))
        .route("/api/clips/{id}/label", post(label_clip))
        .with_state(shared);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

fn err(code: StatusCode, msg: impl ToString) -> Response {
    (code, msg.to_string()).into_response()
}

async fn index() -> Html<String> {
    Html(include_str!("../web/index.html").replace("{{VERSAO}}", env!("CARGO_PKG_VERSION")))
}

// Bootstrap e Bootstrap Icons embutidos no binário: o painel funciona sem internet.

fn vendor(content_type: &'static str, body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

async fn vendor_bootstrap_css() -> Response {
    vendor("text/css; charset=utf-8", include_bytes!("../web/vendor/bootstrap.min.css"))
}

async fn vendor_bootstrap_js() -> Response {
    vendor("text/javascript; charset=utf-8", include_bytes!("../web/vendor/bootstrap.bundle.min.js"))
}

async fn vendor_icons_css() -> Response {
    vendor("text/css; charset=utf-8", include_bytes!("../web/vendor/bootstrap-icons.min.css"))
}

async fn vendor_icons_woff2() -> Response {
    vendor("font/woff2", include_bytes!("../web/vendor/fonts/bootstrap-icons.woff2"))
}

async fn vendor_icons_woff() -> Response {
    vendor("font/woff", include_bytes!("../web/vendor/fonts/bootstrap-icons.woff"))
}

async fn status(State(s): St) -> Json<Status> {
    Json(s.status.lock().unwrap().clone())
}

async fn spectrum(State(s): St) -> Json<crate::shared::FineSpectrum> {
    Json(s.spectrum.lock().unwrap().clone())
}

async fn get_config(State(s): St) -> Json<Config> {
    Json(s.config())
}

async fn put_config(State(s): St, Json(mut new): Json<Config>) -> Json<Config> {
    let old = s.config();
    new.sanitize();
    let devices_changed = new.input_device != old.input_device || new.output_device != old.output_device;
    s.anc.apply(&new.anc, new.enabled);
    s.save_config(new.clone());
    if devices_changed {
        // o caminho monitores→microfone mudou: o modelo medido deixa de valer
        s.anc.invalidate.store(true, std::sync::atomic::Ordering::Relaxed);
        s.status.lock().unwrap().last_error =
            Some("dispositivo de áudio alterado: calibre o cancelador de novo".into());
        let sh = s.clone();
        let _ = tokio::task::spawn_blocking(move || devices::apply(&sh)).await;
    }
    Json(new)
}

async fn get_devices() -> Json<DevicesReport> {
    Json(tokio::task::spawn_blocking(devices::report).await.unwrap_or_default())
}

async fn calibrate(State(s): St) -> StatusCode {
    s.anc.calibrate.store(true, std::sync::atomic::Ordering::Relaxed);
    StatusCode::ACCEPTED
}

async fn record(State(s): St) -> StatusCode {
    s.send(Command::RecordNow);
    StatusCode::ACCEPTED
}

#[derive(Deserialize)]
struct ListQuery {
    /// Rótulo, "sem" para sem rótulo, ou vazio para todos.
    label: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct ClipList {
    clips: Vec<ClipSummary>,
    counts: BTreeMap<String, usize>,
    total: usize,
    storage_mb: f32,
    labels: Vec<&'static str>,
    dir: String,
}

async fn list_clips(State(s): St, Query(q): Query<ListQuery>) -> Json<ClipList> {
    let all = clips::list(&s.clips_dir);
    let counts = clips::counts(&all);
    let filtered: Vec<ClipSummary> = all
        .iter()
        .filter(|c| match q.label.as_deref() {
            None | Some("") => true,
            Some("sem") => c.label.is_none(),
            Some(l) => c.label.as_deref() == Some(l),
        })
        .take(q.limit.unwrap_or(100).min(1000))
        .map(ClipSummary::from)
        .collect();
    Json(ClipList {
        clips: filtered,
        counts,
        total: all.len(),
        storage_mb: clips::storage_bytes(&s.clips_dir) as f32 / (1024.0 * 1024.0),
        labels: LABELS.to_vec(),
        dir: s.clips_dir.display().to_string(),
    })
}

async fn clip_meta(State(s): St, Path(id): Path<String>) -> Response {
    if !clips::valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "id inválido");
    }
    match clips::read_meta(&s.clips_dir, &id) {
        Ok(m) => Json(m).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

async fn clip_audio(State(s): St, Path(id): Path<String>) -> Response {
    if !clips::valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "id inválido");
    }
    match tokio::fs::read(s.clips_dir.join(format!("{id}.wav"))).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "audio/wav")], bytes).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

#[derive(Deserialize)]
struct LabelReq {
    label: Option<String>,
}

async fn label_clip(State(s): St, Path(id): Path<String>, Json(req): Json<LabelReq>) -> Response {
    if !clips::valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "id inválido");
    }
    match clips::set_label(&s.clips_dir, &id, req.label) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn delete_clip(State(s): St, Path(id): Path<String>) -> Response {
    if !clips::valid_id(&id) {
        return err(StatusCode::BAD_REQUEST, "id inválido");
    }
    match clips::delete(&s.clips_dir, &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}
