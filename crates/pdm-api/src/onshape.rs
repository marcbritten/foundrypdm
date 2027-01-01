//! Onshape → PDM: export STEP (or STL/PDF) via Onshape's public REST API
//! and check the file in as a version so manufacturing sees the current model.
use std::time::Duration;

use pdm_core::PdmError;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::AppState;

#[derive(Debug, Clone)]
pub struct OnshapeSettings {
    pub base_url: String,
    pub access_key: String,
    pub secret: String,
    pub default_project_id: Option<Uuid>,
    pub folder_sync_enabled: bool,
    /// Folder sync imports parts (not assemblies) as router parts.
    pub folder_sync_router: bool,
}

impl OnshapeSettings {
    pub fn from_json(v: &Value) -> Self {
        Self {
            base_url: v
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("https://cad.onshape.com")
                .trim()
                .trim_end_matches('/')
                .to_string(),
            access_key: v
                .get("access_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            secret: v
                .get("secret")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            default_project_id: v
                .get("default_project_id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok()),
            folder_sync_enabled: v
                .get("folder_sync_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            folder_sync_router: v
                .get("folder_sync_router")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    pub fn configured(&self) -> bool {
        !self.access_key.is_empty() && !self.secret.is_empty()
    }

    pub fn public(&self) -> Value {
        json!({
            "base_url": self.base_url,
            "access_key": self.access_key,
            "secret_set": !self.secret.is_empty(),
            "configured": self.configured(),
            "default_project_id": self.default_project_id,
            "folder_sync_enabled": self.folder_sync_enabled,
            "folder_sync_router": self.folder_sync_router,
        })
    }
}

pub struct SendReq {
    pub document_id: String,
    pub workspace_id: String,
    pub element_id: String,
    pub element_type: String,
    pub project_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub part_number: Option<String>,
    pub description: Option<String>,
    pub format: String,
    pub part_id: Option<String>,
    pub part_name: Option<String>,
    pub source_element_id: Option<String>,
    /// BOM sub-assembly picks live in another document (usually a version):
    /// these override the panel's document/workspace for the export.
    pub source_document_id: Option<String>,
    pub source_workspace_id: Option<String>,
    pub source_workspace_type: Option<String>,
    pub source_configuration: Option<String>,
    /// "Send as router part": mark the item a sheet part and chain the
    /// SolidCraft conversion into a flat-pattern DXF (router layers) the
    /// router nest accepts.
    pub router: bool,
}

fn http_err(e: reqwest::Error) -> PdmError {
    PdmError::Internal(format!("onshape: {e}"))
}

/// Where the export actually happens: the panel's element, or — for BOM
/// sub-assembly picks — the source document/version the item lives in.
fn export_target(req: &SendReq) -> (String, String, String, String) {
    let doc = req
        .source_document_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(req.document_id.as_str());
    let ws = req
        .source_workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(req.workspace_id.as_str());
    let ws_seg = req
        .source_workspace_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("w");
    let eid = req
        .source_element_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(req.element_id.as_str());
    (
        doc.to_string(),
        ws.to_string(),
        ws_seg.to_string(),
        eid.to_string(),
    )
}

fn translation_kind(element_type: &str) -> &'static str {
    match element_type.to_ascii_lowercase().as_str() {
        "assembly" | "assemblies" => "assemblies",
        "drawing" | "drawings" => "drawings",
        _ => "partstudios",
    }
}

fn translation_url(
    base: &str,
    kind: &str,
    doc: &str,
    context: &str,
    context_id: &str,
    element: &str,
) -> String {
    format!("{base}/api/{kind}/d/{doc}/{context}/{context_id}/e/{element}/translations")
}

struct OnshapeClient<'a> {
    http: reqwest::Client,
    task: Option<(&'a AppState, Uuid, Uuid)>,
    max_retry_delay: u64,
}

impl OnshapeClient<'_> {
    fn new(seconds: u64) -> Result<Self, PdmError> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(seconds))
                .build()
                .map_err(http_err)?,
            task: None,
            max_retry_delay: 0,
        })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, PdmError> {
        // Onshape returns Retry-After in seconds for an endpoint's rate window.
        // Only retry explicit rejections, including when starting a translation.
        for fallback in [15, 30, 60] {
            let response = request
                .try_clone()
                .ok_or_else(|| {
                    PdmError::Internal("an Onshape request with a streaming body can't be retried".into())
                })?
                .send()
                .await
                .map_err(http_err)?;
            if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Ok(response);
            }
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let seconds = retry_after.unwrap_or(fallback);
            if self.max_retry_delay == 0 || seconds > self.max_retry_delay {
                let message = match retry_after {
                    Some(seconds) => format!("Onshape rate limit reached. Retry in {seconds}s."),
                    None => "Onshape rate limit reached. Try again later.".into(),
                };
                return Err(PdmError::RateLimited(message));
            }
            drop(response);
            let seconds = seconds.max(1);
            let progress = if let Some((state, org, job_id)) = self.task {
                pdm_db::get_job(&state.pool, job_id, org)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            if let (Some((state, _, job_id)), Some(job)) = (self.task, &progress) {
                folder_sync_progress(
                    state,
                    job_id,
                    job.progress.unwrap_or(0),
                    &format!("Onshape rate limit: retrying in {seconds}s"),
                )
                .await;
            }
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            if let (Some((state, _, job_id)), Some(job)) = (self.task, progress) {
                folder_sync_progress(state, job_id, job.progress.unwrap_or(0), &job.progress_note)
                    .await;
            }
        }
        let response = request.send().await.map_err(http_err)?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(PdmError::RateLimited(
                "Onshape is still rate limiting requests after retries.".into(),
            ));
        }
        Ok(response)
    }
}

async fn onshape_json(
    client: &OnshapeClient<'_>,
    settings: &OnshapeSettings,
    method: reqwest::Method,
    url: &str,
    body: Option<&Value>,
) -> Result<Value, PdmError> {
    let mut req = client
        .http
        .request(method, url)
        .basic_auth(&settings.access_key, Some(&settings.secret))
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(b) = body {
        req = req.json(b);
    }
    let res = client.send(req).await?;
    let status = res.status();
    let text = res.text().await.map_err(http_err)?;
    if !status.is_success() {
        let snippet: String = text.chars().take(280).collect();
        return Err(PdmError::Internal(format!("onshape {status}: {snippet}")));
    }
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|e| PdmError::Internal(format!("onshape json: {e}")))
}

/// Render the exact selected part or element using the organization's Onshape credentials.
#[derive(serde::Deserialize)]
pub struct PreviewQuery {
    pub document_id: String,
    pub context: String,
    pub context_id: String,
    pub element_id: String,
    pub part_id: Option<String>,
    pub element_type: String,
    pub configuration: Option<String>,
}

pub async fn preview(state: &AppState, org: Uuid, query: &PreviewQuery) -> Result<Value, PdmError> {
    let document = query.document_id.as_str();
    let context = query.context.as_str();
    let context_id = query.context_id.as_str();
    let element = query.element_id.as_str();
    let part = query.part_id.as_deref();
    let kind = query.element_type.as_str();
    let configuration = query.configuration.as_deref();
    if !matches!(context, "w" | "v") || !matches!(kind, "partstudio" | "assembly") {
        return Err(PdmError::Validation(
            "Invalid Onshape preview context or type".into(),
        ));
    }
    for id in [Some(document), Some(context_id), Some(element), part]
        .into_iter()
        .flatten()
    {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(PdmError::Validation(
                "Invalid Onshape preview identifier".into(),
            ));
        }
    }
    let settings =
        OnshapeSettings::from_json(&pdm_db::get_onshape_settings(&state.pool, org).await?);
    if !settings.configured() {
        return Err(PdmError::BadRequest(
            "Onshape API keys are not configured — set them in Settings".into(),
        ));
    }
    let path = if let Some(part_id) = part.filter(|s| !s.is_empty()) {
        format!(
            "parts/d/{document}/{context}/{context_id}/e/{element}/partid/{part_id}/shadedviews"
        )
    } else {
        let resource = if kind == "assembly" {
            "assemblies"
        } else {
            "partstudios"
        };
        format!("{resource}/d/{document}/{context}/{context_id}/e/{element}/shadedviews")
    };
    let mut url = reqwest::Url::parse(&format!("{}/api/{path}", settings.base_url))
        .map_err(|e| PdmError::Internal(format!("onshape URL: {e}")))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("viewMatrix", "isometric")
            .append_pair("outputWidth", "360")
            .append_pair("outputHeight", "300");
        if let Some(configuration) = configuration.filter(|s| !s.is_empty()) {
            query.append_pair("configuration", configuration);
        }
    }
    let client = OnshapeClient::new(30)?;
    let result = onshape_json(&client, &settings, reqwest::Method::GET, url.as_str(), None).await?;
    let image = result
        .get("images")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .ok_or_else(|| PdmError::Internal("Onshape returned no preview image".into()))?;
    Ok(json!({"image": image}))
}

struct OnshapeExport {
    bytes: Vec<u8>,
    extension: &'static str,
    translation_id: Option<String>,
    version_id: Option<String>,
}

async fn export_bytes(
    client: &OnshapeClient<'_>,
    settings: &OnshapeSettings,
    req: &SendReq,
    format: &str,
) -> Result<OnshapeExport, PdmError> {
    let format_name = format.to_ascii_uppercase();
    let part_id = req
        .part_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (export_doc, export_ws, ws_seg, export_eid) = export_target(req);
    let kind = if part_id.is_some() {
        "partstudios"
    } else {
        translation_kind(&req.element_type)
    };
    let url = translation_url(
        &settings.base_url,
        kind,
        &export_doc,
        &ws_seg,
        &export_ws,
        &export_eid,
    );
    let mut body = json!({
        "formatName": format_name,
        "storeInDocument": false,
    });
    if let Some(pid) = part_id {
        body["partIds"] = json!(pid);
    }
    if let Some(configuration) = req
        .source_configuration
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        body["configuration"] = json!(configuration);
    }
    let mut result =
        onshape_json(client, settings, reqwest::Method::POST, &url, Some(&body)).await?;
    let tid = result
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);

    for poll in 0..=45 {
        let state = result
            .get("requestState")
            .and_then(Value::as_str)
            .unwrap_or("");
        if state.eq_ignore_ascii_case("DONE") {
            break;
        }
        if state.eq_ignore_ascii_case("FAILED") {
            let msg = result
                .get("failureReason")
                .and_then(Value::as_str)
                .unwrap_or("translation failed");
            return Err(PdmError::Internal(format!("onshape export: {msg}")));
        }
        if poll == 45 {
            return Err(PdmError::Internal("Onshape translation timed out".into()));
        }
        let tid = tid.as_deref().ok_or_else(|| {
            PdmError::Internal("Onshape did not provide a translation ID for this export".into())
        })?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        result = onshape_json(
            client,
            settings,
            reqwest::Method::GET,
            &format!("{}/api/translations/{tid}", settings.base_url),
            None,
        )
        .await?;
    }
    let fid = result
        .get("resultExternalDataIds")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .ok_or_else(|| PdmError::Internal("onshape export produced no file".into()))?;
    let download = client
        .http
        .get(format!(
            "{}/api/documents/d/{}/externaldata/{fid}",
            settings.base_url, export_doc
        ))
        .basic_auth(&settings.access_key, Some(&settings.secret));
    let bytes = client
        .send(download)
        .await?
        .error_for_status()
        .map_err(http_err)?
        .bytes()
        .await
        .map_err(http_err)?;
    let ext = match format_name.as_str() {
        "STL" => "stl",
        "PDF" => "pdf",
        _ => "step",
    };
    Ok(OnshapeExport {
        bytes: bytes.to_vec(),
        extension: ext,
        translation_id: tid,
        version_id: result.get("versionId").and_then(Value::as_str)
            .filter(|id| !id.is_empty()).map(str::to_owned),
    })
}

/// The material a `/api/parts` entry names for `part_id`, when the entry
/// names one. Only the entry for the requested part is read.
fn extract_part_material(v: &Value, part_id: Option<&str>) -> Option<String> {
    let parts = v.as_array()?;
    let entry = parts
        .iter()
        .find(|p| {
            part_id.is_some_and(|id| {
                p.get("partId")
                    .and_then(Value::as_str)
                    .is_some_and(|pid| pid == id)
            })
        })
        .or_else(|| {
            // No part id was requested: a single-entry answer is unambiguous.
            if part_id.is_none() && parts.len() == 1 {
                parts.first()
            } else {
                None
            }
        })?;
    let material = match entry.get("material") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| o.get("material").and_then(Value::as_str).map(str::to_string)),
        _ => None,
    }
    .or_else(|| {
        entry
            .get("materialName")
            .or_else(|| entry.get("material_name"))
            .or_else(|| entry.get("materialDescription"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    material.filter(|m| !m.trim().is_empty())
}

/// Picker payload: the document's tabs plus each Part Studio's bodies and each
/// Assembly's top-level BOM entries, so the panel can offer a full picker.
pub async fn picker(
    state: &AppState,
    org: Uuid,
    document_id: &str,
    workspace_id: &str,
) -> Result<Value, PdmError> {
    let settings =
        OnshapeSettings::from_json(&pdm_db::get_onshape_settings(&state.pool, org).await?);
    if !settings.configured() {
        return Err(PdmError::BadRequest(
            "Onshape API keys are not configured — set them in Settings".into(),
        ));
    }
    let client = OnshapeClient::new(30)?;
    picker_elements(&client, &settings, document_id, workspace_id, true).await
}

async fn picker_elements(
    client: &OnshapeClient<'_>,
    settings: &OnshapeSettings,
    document_id: &str,
    workspace_id: &str,
    include_bom: bool,
) -> Result<Value, PdmError> {
    let elements = onshape_json(
        client,
        settings,
        reqwest::Method::GET,
        &format!(
            "{}/api/documents/d/{}/w/{}/elements",
            settings.base_url, document_id, workspace_id
        ),
        None,
    )
    .await?;
    let elements = elements.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for el in &elements {
        let etype_raw = el
            .get("elementType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let etype = etype_raw.to_lowercase().replace('_', "");
        if etype != "assembly" && etype != "partstudio" {
            continue; // skip blobs, BOMs, drawings
        }
        let id = el
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = el
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut parts = Vec::new();
        if etype == "partstudio" && !id.is_empty() {
            let ps = onshape_json(
                client,
                settings,
                reqwest::Method::GET,
                &format!(
                    "{}/api/parts/d/{}/w/{}/e/{}",
                    settings.base_url, document_id, workspace_id, id
                ),
                None,
            )
            .await?;
            {
                parts = ps
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|p| {
                        Some(json!({
                            "id": p.get("partId").and_then(Value::as_str)?,
                            "name": p.get("name").and_then(Value::as_str)?,
                        }))
                    })
                    .collect();
            }
        }
        let mut subassemblies = Vec::new();
        if include_bom
            && etype == "assembly"
            && !id.is_empty()
            && let Ok(bom) = onshape_json(
                client,
                settings,
                reqwest::Method::GET,
                &format!(
                    "{}/api/assemblies/d/{}/w/{}/e/{}/bom",
                    settings.base_url, document_id, workspace_id, id
                ),
                None,
            )
            .await
        {
            let rows = bom
                .get("bomTable")
                .and_then(|t| t.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for r in rows {
                if r.get("itemSource")
                    .and_then(|s| s.get("indentLevel"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    != 0
                {
                    continue;
                }
                let src = r.get("itemSource");
                let Some(document_id_s) = src
                    .and_then(|s| s.get("documentId"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(element_id_s) =
                    src.and_then(|s| s.get("elementId")).and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(wvm_id) = src.and_then(|s| s.get("wvmId")).and_then(Value::as_str) else {
                    continue;
                };
                subassemblies.push(json!({
                        "name": r.get("name").and_then(Value::as_str).unwrap_or(""),
                        "document_id": document_id_s,
                        "wvm_type": src.and_then(|s| s.get("wvmType")).and_then(Value::as_str).unwrap_or("v"),
                        "wvm_id": wvm_id,
                        "element_id": element_id_s,
                        "part_id": src.and_then(|s| s.get("partId")).and_then(Value::as_str).unwrap_or(""),
                        "configuration": src.and_then(|s| s.get("configuration")).and_then(Value::as_str).unwrap_or(""),
                    }));
            }
        }
        out.push(json!({
            "id": id,
            "name": name,
            "type": etype,
            "parts": parts,
            "subassemblies": subassemblies,
        }));
    }
    Ok(json!({ "elements": out }))
}

pub async fn folder_name(settings: &OnshapeSettings, folder: &str) -> Result<String, PdmError> {
    get_folder_name(&OnshapeClient::new(30)?, settings, folder).await
}

async fn get_folder_name(
    client: &OnshapeClient<'_>,
    settings: &OnshapeSettings,
    folder: &str,
) -> Result<String, PdmError> {
    if !settings.configured() || folder.is_empty() || !folder.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(PdmError::Validation(
            "Configure Onshape and enter a valid folder ID".into(),
        ));
    }
    let data = onshape_json(
        client,
        settings,
        reqwest::Method::GET,
        &format!("{}/api/folders/{folder}", settings.base_url),
        None,
    )
    .await?;
    Ok(data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(folder)
        .to_string())
}

fn is_direct_folder_document(document: &Value, folder: &str) -> bool {
    document.get("jsonType").and_then(Value::as_str) == Some("document-summary")
        && document.get("parentId").and_then(Value::as_str) == Some(folder)
}

#[derive(serde::Serialize)]
pub(crate) struct FolderSyncSummary {
    pub documents: usize,
    pub imported: usize,
    pub conflicts: Vec<String>,
    pub errors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The org ended the sync; what was imported before stands.
    pub ended: bool,
}

async fn folder_sync_progress(state: &AppState, job_id: Uuid, progress: i16, note: &str) {
    if let Err(e) = pdm_db::set_job_progress(&state.pool, job_id, progress, note).await {
        tracing::warn!(%job_id, "Onshape sync progress: {e}");
    }
}

/// Import direct child documents; a document's parentId is checked explicitly
/// because Onshape's search can include unrelated results.
pub(crate) async fn sync_folder(
    state: &AppState,
    org: Uuid,
    user: Uuid,
    project: Uuid,
    folder: &str,
    job_id: Uuid,
) -> Result<FolderSyncSummary, PdmError> {
    let settings =
        OnshapeSettings::from_json(&pdm_db::get_onshape_settings(&state.pool, org).await?);
    if !settings.folder_sync_enabled {
        return Err(PdmError::BadRequest(
            "Onshape folder sync is disabled".into(),
        ));
    }
    let mut client = OnshapeClient::new(120)?;
    client.task = Some((state, org, job_id));
    client.max_retry_delay = 900;
    get_folder_name(&client, &settings, folder).await?;
    let mut documents = Vec::new();
    let mut offset = 0;
    loop {
        let url = format!(
            "{}/api/documents?filter=5&parentId={folder}&limit=20&offset={offset}",
            settings.base_url
        );
        let page = onshape_json(&client, &settings, reqwest::Method::GET, &url, None).await?;
        let entries = page
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| PdmError::Internal("Onshape document listing has no items".into()))?;
        documents.extend(
            entries
                .iter()
                .filter(|d| is_direct_folder_document(d, folder))
                .cloned(),
        );
        if page
            .get("next")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            break;
        }
        offset += 20;
        if offset > 20000 {
            return Err(PdmError::Internal(
                "Onshape folder listing exceeds the sync limit".into(),
            ));
        }
    }
    let mut imported = 0usize;
    let mut errors = Vec::new();
    let mut conflicts = Vec::new();
    let mut error = None;
    let mut ended = false;
    'documents: for (index, doc) in documents.iter().enumerate() {
        // An end request stops the sync between documents: whatever has been
        // imported so far stands, the rest is not touched.
        if folder_sync_end_requested(state, org, project, job_id).await? {
            ended = true;
            break;
        }
        let Some(did) = doc.get("id").and_then(Value::as_str) else {
            continue;
        };
        let document = doc.get("name").and_then(Value::as_str).unwrap_or(did);
        let position = format!("Document {}/{}", index + 1, documents.len());
        let progress = (index * 100 / documents.len()) as i16;
        folder_sync_progress(
            state,
            job_id,
            progress,
            &format!("{position}: reading {document}"),
        )
        .await;
        let full = match onshape_json(
            &client,
            &settings,
            reqwest::Method::GET,
            &format!("{}/api/documents/{did}", settings.base_url),
            None,
        )
        .await
        {
            Ok(v) => v,
            Err(e @ PdmError::RateLimited(_)) => {
                error = Some(format!("{position} ({document}): {e}"));
                break;
            }
            Err(e) => {
                errors.push(format!("{did}: {e}"));
                continue;
            }
        };
        let Some(wid) = full
            .get("defaultWorkspace")
            .and_then(|x| x.get("id"))
            .and_then(Value::as_str)
        else {
            errors.push(format!("{did}: no default workspace"));
            continue;
        };
        let entries = match picker_elements(&client, &settings, did, wid, false).await {
            Ok(v) => v,
            Err(e @ PdmError::RateLimited(_)) => {
                error = Some(format!("{position} ({document}): {e}"));
                break;
            }
            Err(e) => {
                errors.push(format!("{did}: {e}"));
                continue;
            }
        };
        for el in entries
            .get("elements")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let eid = el.get("id").and_then(Value::as_str).unwrap_or("");
            let typ = el.get("type").and_then(Value::as_str).unwrap_or("");
            let mut targets: Vec<(Option<&str>, &str)> = Vec::new();
            if typ == "assembly" {
                targets.push((
                    None,
                    el.get("name").and_then(Value::as_str).unwrap_or("Assembly"),
                ));
            }
            if typ == "partstudio" {
                for p in el
                    .get("parts")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(id) = p.get("id").and_then(Value::as_str) {
                        targets.push((
                            Some(id),
                            p.get("name").and_then(Value::as_str).unwrap_or(id),
                        ));
                    }
                }
            }
            for (part, name) in targets {
                let current = OnshapeSettings::from_json(
                    &pdm_db::get_onshape_settings(&state.pool, org).await?,
                );
                if !current.folder_sync_enabled {
                    return Err(PdmError::BadRequest(
                        "Onshape folder sync was disabled".into(),
                    ));
                }
                let existing =
                    pdm_db::find_item_by_onshape(&state.pool, org, did, eid, part).await?;
                if let Some(item) = &existing
                    && item.project_id != project
                {
                    conflicts.push(format!(
                        "{name}: already in another project ({})",
                        item.part_number
                    ));
                    continue;
                }
                let request = SendReq {
                    document_id: did.into(),
                    workspace_id: wid.into(),
                    element_id: eid.into(),
                    element_type: typ.into(),
                    project_id: Some(project),
                    item_id: existing.map(|i| i.id),
                    part_number: None,
                    description: Some(name.into()),
                    format: "STEP".into(),
                    part_id: part.map(str::to_string),
                    part_name: None,
                    source_element_id: None,
                    source_document_id: None,
                    source_workspace_id: None,
                    source_workspace_type: None,
                    source_configuration: None,
                    // Parts (not assemblies) go in as router parts when the
                    // org turned that on for folder sync.
                    router: part.is_some() && current.folder_sync_router,
                };
                let kind = if part.is_some() { "part" } else { "assembly" };
                folder_sync_progress(
                    state,
                    job_id,
                    progress,
                    &format!("{position}: importing {kind} {name} as STEP"),
                )
                .await;
                match import_to_pdm(&client, state, org, user, &settings, request).await {
                    Ok(_) => imported += 1,
                    Err(e @ PdmError::RateLimited(_)) => {
                        error = Some(format!("{position} ({name}): {e}"));
                        break 'documents;
                    }
                    Err(e) => errors.push(format!("{name}: {e}")),
                }
            }
        }
    }
    Ok(FolderSyncSummary {
        documents: documents.len(),
        imported,
        conflicts,
        errors,
        error,
        ended,
    })
}

/// Whether the org asked to end the project's running folder sync, from the
/// folder sync's End or from the job's End (checked between documents by
/// [`sync_folder`]).
async fn folder_sync_end_requested(
    state: &AppState,
    org: Uuid,
    project: Uuid,
    job_id: Uuid,
) -> Result<bool, PdmError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM onshape_folder_sync
                         WHERE project_id=$1 AND org_id=$2 AND cancel_requested)
             OR EXISTS (SELECT 1 FROM jobs WHERE id=$3 AND org_id=$2 AND cancel_requested)",
    )
    .bind(project)
    .bind(org)
    .bind(job_id)
    .fetch_one(&state.pool)
    .await
    .map_err(PdmError::Db)?)
}

/// Export the Onshape element and check it in as a PDM version.
pub async fn send_to_pdm(
    state: &AppState,
    org: Uuid,
    user_id: Uuid,
    settings: &OnshapeSettings,
    req: SendReq,
) -> Result<Value, PdmError> {
    import_to_pdm(
        &OnshapeClient::new(120)?,
        state,
        org,
        user_id,
        settings,
        req,
    )
    .await
}

async fn import_to_pdm(
    client: &OnshapeClient<'_>,
    state: &AppState,
    org: Uuid,
    user_id: Uuid,
    settings: &OnshapeSettings,
    req: SendReq,
) -> Result<Value, PdmError> {
    if let Some(kind) = req
        .source_workspace_type
        .as_deref()
        .filter(|s| !s.is_empty())
        && kind != "w"
        && kind != "v"
    {
        return Err(PdmError::Validation(
            "Onshape source must be a workspace or version".into(),
        ));
    }
    if !settings.configured() {
        return Err(PdmError::BadRequest(
            "Onshape API keys are not configured — set them in Settings".into(),
        ));
    }
    let (lookup_doc, lookup_ws, lookup_ws_seg, lookup_element) = export_target(&req);
    let existing_item_id = match req.item_id {
        Some(id) => Some(id),
        None => pdm_db::find_item_by_onshape(
            &state.pool,
            org,
            &lookup_doc,
            &lookup_element,
            req.part_id.as_deref(),
        )
        .await?
        .map(|item| item.id),
    };
    let router = req.router
        || match existing_item_id {
            Some(id) => pdm_db::is_onshape_router_part(&state.pool, org, id).await?,
            None => false,
        };
    if router
        && (!std::env::var("PDM_SOLVECRAFT_CLI").is_ok_and(|p| !p.trim().is_empty())
            || !pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::CadCli)
                .await?
                .enabled)
    {
        return Err(PdmError::BadRequest(
            "Sending a router part requires the SolidCraft CLI to be configured and enabled in Settings › System".into(),
        ));
    }
    let format = if router || req.format.trim().is_empty() {
        "STEP"
    } else {
        req.format.trim()
    };
    let export = export_bytes(client, settings, &req, format).await?;
    let ext = export.extension;
    if export.bytes.is_empty() {
        return Err(PdmError::Internal("onshape export was empty".into()));
    }
    let classification = if req.element_type.to_ascii_lowercase().contains("assembl") {
        "ASM"
    } else {
        "BE"
    };
    let item_id = if let Some(id) = existing_item_id {
        id
    } else {
        let project_id = req.project_id.ok_or_else(|| {
            PdmError::BadRequest(
                "pick a PDM project (or set a default in Settings ▸ Onshape)".into(),
            )
        })?;
        let prefixes = pdm_db::list_part_number_prefixes(&state.pool, org).await?;
        let prefix = pdm_core::prefix_for_category(&prefixes, classification);
        let part_number = match req
            .part_number
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(pn) => pn.to_string(),
            None => match req
                .part_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(name) => name.to_string(),
                None => {
                    let seq = pdm_db::next_part_number(&state.pool, org, &prefix).await?;
                    pdm_core::generate_part_number(&prefix, seq)
                }
            },
        };
        let desc = req.description.clone().unwrap_or_else(|| {
            req.part_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Onshape {}/{}", lookup_doc, lookup_element))
        });
        pdm_db::create_item(
            &state.pool,
            org,
            project_id,
            None,
            &part_number,
            &desc,
            classification,
            Some(user_id),
        )
        .await?
        .id
    };

    let (sha, size) = state
        .store
        .put_content_addressed(&export.bytes)
        .await
        .map_err(|e| PdmError::Storage(e.to_string()))?;
    let blob = pdm_db::upload_blob(
        &state.pool,
        org,
        &sha,
        i64::try_from(size).map_err(|_| PdmError::Validation("file too large".into()))?,
        &sha,
    )
    .await?;

    let item = pdm_db::get_item(&state.pool, item_id, org)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))?;
    let filename = format!("{}.{}", item.part_number, ext);
    pdm_core::check_name("File", &filename)?;
    let mime = match ext {
        "stl" => "model/stl",
        "pdf" => "application/pdf",
        _ => "application/step",
    };

    let lease = pdm_db::acquire_lock(
        &state.pool,
        item_id,
        user_id,
        "onshape",
        "",
        None,
        state.lease_hours,
    )
    .await?
    .ok_or_else(|| {
        PdmError::conflict_because(
            "held_elsewhere",
            "item is locked by another user or workstation",
        )
    })?;
    let mut commit_message = format!(
        "Onshape {format} document {lookup_doc} / {lookup_ws_seg} {lookup_ws} / element {lookup_element}{}",
        req.part_id
            .as_ref()
            .map(|id| format!(" / part {id}"))
            .unwrap_or_default()
    );
    if let Some(version) = export.version_id
        && (lookup_ws_seg != "v" || version != lookup_ws)
    {
        commit_message.push_str(&format!(" / version {version}"));
    }
    if let Some(translation) = export.translation_id {
        commit_message.push_str(&format!(" / translation {translation}"));
    }
    let checked_in = async {
        let file = pdm_db::ensure_file(&state.pool, item_id, &filename, mime).await?;
        if router {
            pdm_db::checkin_onshape_router(
                &state.pool,
                org,
                &file,
                blob.id,
                user_id,
                &commit_message,
                &filename,
            )
            .await
        } else {
            let head = pdm_db::get_head_version(&state.pool, file.id).await?;
            pdm_db::create_version(
                &state.pool,
                file.id,
                blob.id,
                user_id,
                &commit_message,
                head.as_ref().map(|v| v.id),
                ext,
                false,
            )
            .await
        }
    }
    .await;
    if checked_in.is_err() {
        let _ = pdm_db::delete_lock(&state.pool, lease.id).await;
    }
    let version = checked_in?;
    let job_payload = json!({ "version_id": version.id, "item_id": item_id, "filename": filename });
    let _ = pdm_db::enqueue_job(&state.pool, org, "design.analyze", &job_payload).await;
    let _ = pdm_db::enqueue_job(&state.pool, org, "preview.render", &job_payload).await;
    let _ = pdm_db::enqueue_job(&state.pool, org, "preview.model", &job_payload).await;

    for (k, v) in [
        ("source", json!("onshape")),
        ("onshape.document_id", json!(lookup_doc)),
        ("onshape.workspace_id", json!(lookup_ws)),
        ("onshape.workspace_type", json!(lookup_ws_seg)),
        ("onshape.element_id", json!(lookup_element)),
        ("onshape.format", json!(format)),
        (
            "onshape.part_id",
            json!(req.part_id.clone().unwrap_or_default()),
        ),
        (
            "onshape.part_name",
            json!(req.part_name.clone().unwrap_or_default()),
        ),
    ] {
        let _ = pdm_db::upsert_property(&state.pool, org, item_id, k, "string", &v).await;
    }

    // A router part's material, when Onshape names one for this part, fills
    // the sheet-metal spec only when it is empty. A failed lookup or a part
    // with no material in Onshape leaves the spec as it was.
    if router && req.part_id.as_deref().is_some_and(|p| !p.is_empty()) {
        let part_detail = onshape_json(
            client,
            settings,
            reqwest::Method::GET,
            &format!(
                "{}/api/parts/d/{}/{}/{}/e/{}",
                settings.base_url, lookup_doc, lookup_ws_seg, lookup_ws, lookup_element
            ),
            None,
        )
        .await
        .ok();
        if let Some(material) = part_detail
            .as_ref()
            .and_then(|v| extract_part_material(v, req.part_id.as_deref()))
        {
            let _ = pdm_db::fill_sheet_metal_spec_missing(
                &state.pool,
                org,
                item_id,
                Some(&material),
                None,
            )
            .await;
        }
    }

    let _ = pdm_db::delete_lock(&state.pool, lease.id).await;

    Ok(json!({
        "item_id": item_id,
        "part_number": item.part_number,
        "version": version,
        "filename": filename,
        "size_bytes": size,
        "sha256": sha,
        "flat_pattern_queued": router,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{
        OnshapeClient, OnshapeSettings, SendReq, export_bytes, extract_part_material,
        is_direct_folder_document, translation_url,
    };
    use serde_json::{Value, json};

    #[tokio::test]
    async fn retries_rejected_translation_request_with_the_same_body() {
        use axum::{Router, http::StatusCode, routing::post};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/translations",
            post({
                let calls = calls.clone();
                move |body: String| {
                    let calls = calls.clone();
                    async move {
                        assert_eq!(body, r#"{"formatName":"STEP"}"#);
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "1")])
                        } else {
                            (StatusCode::ACCEPTED, [("retry-after", "0")])
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = OnshapeClient::new(5).unwrap();
        client.max_retry_delay = 900;
        let started = tokio::time::Instant::now();
        let response = client
            .send(
                client
                    .http
                    .post(format!("http://{address}/translations"))
                    .json(&json!({"formatName":"STEP"})),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
        server.abort();
    }

    #[test]
    fn folder_membership_excludes_unrelated_documents_and_folders() {
        assert!(is_direct_folder_document(
            &json!({"jsonType":"document-summary","parentId":"folder"}),
            "folder"
        ));
        assert!(!is_direct_folder_document(
            &json!({"jsonType":"document-summary","parentId":"nested"}),
            "folder"
        ));
        assert!(!is_direct_folder_document(
            &json!({"jsonType":"folder","parentId":"folder"}),
            "folder"
        ));
        assert!(!is_direct_folder_document(
            &json!({"jsonType":"document-summary"}),
            "folder"
        ));
    }

    #[test]
    fn part_material_reads_only_the_requested_part() {
        let parts = json!([
            {"partId": "p1", "name": "Panel", "material": {"name": "Birch plywood"}},
            {"partId": "p2", "name": "Bracket", "material": "Steel"},
            {"partId": "p3", "name": "Spacer"}
        ]);
        assert_eq!(
            extract_part_material(&parts, Some("p1")).as_deref(),
            Some("Birch plywood")
        );
        assert_eq!(
            extract_part_material(&parts, Some("p2")).as_deref(),
            Some("Steel")
        );
        assert_eq!(extract_part_material(&parts, Some("p3")), None);
        assert_eq!(extract_part_material(&parts, Some("nope")), None);
        assert_eq!(extract_part_material(&parts, None), None);
    }

    #[test]
    fn translation_paths_separate_context_from_id() {
        assert_eq!(
            translation_url(
                "https://cad.onshape.com",
                "partstudios",
                "doc",
                "w",
                "workspace",
                "element"
            ),
            "https://cad.onshape.com/api/partstudios/d/doc/w/workspace/e/element/translations"
        );
        assert_eq!(
            translation_url(
                "https://cad.onshape.com",
                "assemblies",
                "doc",
                "v",
                "version",
                "element"
            ),
            "https://cad.onshape.com/api/assemblies/d/doc/v/version/e/element/translations"
        );
    }

    /// The send's `router` flag reaches the export: absent reads as false,
    /// set reads as set (the route passes it to [`SendReq`]).
    #[test]
    fn send_requests_carry_the_router_flag() {
        let plain: crate::routes::OnshapeSendReq = serde_json::from_value(json!({
            "document_id": "d", "workspace_id": "w", "element_id": "e"
        }))
        .unwrap();
        assert_eq!(plain.router, None);
        let router: crate::routes::OnshapeSendReq = serde_json::from_value(json!({
            "document_id": "d", "workspace_id": "w", "element_id": "e", "router": true
        }))
        .unwrap();
        assert_eq!(router.router, Some(true));
    }

    /// A full export against a fake Onshape: the translation request names the
    /// format and the picked part/configuration, the poll is followed to DONE,
    /// and the translated file is downloaded from the source document — the
    /// BOM sub-assembly pick's document, not the panel's.
    #[tokio::test]
    async fn export_bytes_requests_the_translation_and_downloads_its_file() {
        use axum::{
            Json, Router,
            http::StatusCode,
            routing::{get, post},
        };
        use std::sync::Arc;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let step = b"ISO-10303-21; fake router panel".to_vec();
        let seen = Arc::new(Mutex::new(None::<Value>));
        let polls = Arc::new(AtomicUsize::new(0));
        let served = step.clone();

        let app = Router::new()
            .route(
                "/api/partstudios/d/source-doc/w/source-ws/e/source-el/translations",
                post({
                    let seen = seen.clone();
                    move |body: Json<Value>| {
                        let seen = seen.clone();
                        async move {
                            *seen.lock().unwrap() = Some(body.0.clone());
                            (
                                StatusCode::ACCEPTED,
                                Json(json!({"id": "t1", "requestState": "IN_PROGRESS"})),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/translations/t1",
                get({
                    let polls = polls.clone();
                    move || {
                        let polls = polls.clone();
                        async move {
                            polls.fetch_add(1, Ordering::SeqCst);
                            Json(json!({
                                "requestState": "DONE",
                                "versionId": "version-from-onshape",
                                "resultExternalDataIds": ["f1"]
                            }))
                        }
                    }
                }),
            )
            .route(
                "/api/documents/d/source-doc/externaldata/f1",
                get(move || {
                    let step = served.clone();
                    async move { (StatusCode::OK, step) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let settings = OnshapeSettings {
            base_url: format!("http://{address}"),
            access_key: "key".into(),
            secret: "secret".into(),
            default_project_id: None,
            folder_sync_enabled: false,
            folder_sync_router: false,
        };
        let req = SendReq {
            document_id: "panel-doc".into(),
            workspace_id: "panel-ws".into(),
            element_id: "panel-el".into(),
            element_type: "partstudio".into(),
            project_id: None,
            item_id: None,
            part_number: None,
            description: None,
            format: "STEP".into(),
            part_id: Some("part-1".into()),
            part_name: None,
            source_element_id: Some("source-el".into()),
            source_document_id: Some("source-doc".into()),
            source_workspace_id: Some("source-ws".into()),
            source_workspace_type: Some("w".into()),
            source_configuration: Some("cfg-1".into()),
            router: true,
        };
        let client = OnshapeClient::new(10).unwrap();
        let export = export_bytes(&client, &settings, &req, "STEP").await.unwrap();

        let body = seen.lock().unwrap().clone().expect("translation request");
        assert_eq!(body["formatName"], json!("STEP"));
        assert_eq!(body["storeInDocument"], json!(false));
        assert_eq!(body["partIds"], json!("part-1"));
        assert_eq!(body["configuration"], json!("cfg-1"));
        assert!(polls.load(Ordering::SeqCst) >= 1, "the poll was followed");
        assert_eq!(export.bytes, step);
        assert_eq!(export.extension, "step");
        assert_eq!(export.translation_id.as_deref(), Some("t1"));
        assert_eq!(export.version_id.as_deref(), Some("version-from-onshape"));
        server.abort();
    }
}
