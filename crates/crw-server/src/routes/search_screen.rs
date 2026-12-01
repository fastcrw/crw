//! `POST /v1/search/screen`: safety verdicts for results built outside the
//! engine (the cloud's plain search). Same rules as the in-engine screen, so
//! they live in one place: `crw_search::safety`.

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use crw_core::error::CrwError;
use crw_search::safety;
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::state::AppState;

/// The engine's per-source upstream row cap (`transform.rs` `MAX_UPSTREAM_ROWS`).
const MAX_ITEMS: usize = 500;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenRequest {
    pub results: Vec<ScreenItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenItem {
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub markdown: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Verdict {
    pub blocked: bool,
    pub flags: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenResponse {
    pub verdicts: Vec<Verdict>,
}

pub async fn screen(
    State(state): State<AppState>,
    body: Result<Json<ScreenRequest>, JsonRejection>,
) -> Result<Json<ScreenResponse>, AppError> {
    let Json(req) = body.map_err(AppError::from)?;
    if req.results.len() > MAX_ITEMS {
        return Err(CrwError::InvalidRequest(format!(
            "`results` has {} items; the limit is {MAX_ITEMS}",
            req.results.len()
        ))
        .into());
    }
    let list = safety::current(&state.blocklist);
    let verdicts = req
        .results
        .iter()
        .map(|r| {
            let text = format!("{}\n{}", r.description, r.markdown);
            Verdict {
                blocked: safety::blocked(&list, &r.url),
                flags: safety::flags(&r.url, &r.title, &text),
            }
        })
        .collect();
    Ok(Json(ScreenResponse { verdicts }))
}
