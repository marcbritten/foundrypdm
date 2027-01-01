//! The PDM server over HTTP: the agent's [`Server`] trait against a FoundryPDM server
//! (milestone M6).
//!
//! - **Who acts:** the sign-in token decides. [`HttpServer::holder`] is the holder for this
//!   computer as the server knows it: the token's user, by email. A call naming another user, or
//!   no workstation, is refused before anything is sent, not quietly done as the token's user.
//! - **Transport:** `https://`, or `http://` to this computer only (a scratch server). Redirects
//!   are never followed. TLS (rustls) trusts the operating system's certificate store; there is
//!   no switch to skip verification. A refused certificate is reported by its reason (an
//!   untrusted issuer, another name, run out), not as a bare "Connection Failed".
//! - **Refusals** are read from the server's `error.reason`, never from its wording.
//! - **The token** goes in the `Authorization` header only: never in an error, a log line or the
//!   configuration file.
//! - **An item added but never checked in** has no version. [`Server::find`] treats it as absent,
//!   and [`Server::add`] finishes it when this user owns it (an add that stopped half way).

pub mod tokens;

use pdm_agent_core::config::is_loopback_url;
use pdm_agent_core::hash::sha256_bytes;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{
    AgentJob, AuditPage, AuditRow, BomType, CamEvent, CamFileRef, CamPieceRef, CamProgram, CamRecord, Holder, Item, ItemFields, Lease, Link, LinkKind, MAX_OCCURRENCES, NestInfo,
    NestMount, PathCheck, Result, Server, ServerError, TypedLink, TypedUnresolved, Uses, Version, collapse_links, collapse_links_typed, collapse_unresolved,
    collapse_unresolved_typed,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The largest answer the agent reads; the server's own upload cap is 2 GiB.
const MAX_BODY: u64 = 2 * 1024 * 1024 * 1024;
/// Items per page when listing.
const PAGE: usize = 500;
/// The capability word for version references (upstream PR 109, with PR 108's `GET /versions/{id}`).
pub const VERSION_REFERENCES: &str = "version_references";
/// The capability word for unresolved references: the files a version uses that are not in the PDM.
pub const UNRESOLVED_REFERENCES: &str = "unresolved_references";
/// The capability word for BOM types: each reference and unresolved name may carry its count of
/// each BOM type (`bom_types`), and the design says whether it has bodies of its own (`own_bodies`).
pub const BOM_TYPES: &str = "bom_types";
/// The capability word for reported references: the server records whether a check-in named its
/// references, also as empty lists (`references_reported`).
pub const REFERENCES_REPORTED: &str = "references_reported";
/// The longest page of `GET /versions/{id}/references` that upstream gives.
const REFERENCE_PAGE: usize = 1000;
/// The longest the always-running agent's periodic check may wait, so a dead server doesn't hold
/// up the requests queued behind it.
const CHECK_WITHIN: Duration = Duration::from_secs(10);

/// The PDM server, signed in with one user's token.
pub struct HttpServer {
    base: String,
    token: String,
    agent: ureq::Agent,
    /// The same with [`CHECK_WITHIN`] as its limits, for [`Server::check`].
    probe: ureq::Agent,
    user_id: String,
    email: String,
    /// The account's role from `/me`, read again by every [`Server::check`]; anything unreadable
    /// counts as `viewer` (the least).
    role: std::sync::Mutex<String>,
    /// The setup and CAM project of each job path and piece item, as found or made in this process.
    cam_projects: std::sync::Mutex<HashMap<(String, String), (String, String)>>,
    /// True once `GET /nc-programs/{id}` had no route (upstream before PR #107): the agent then
    /// reads one program from the list.
    no_program_route: AtomicBool,
    /// The optional features from `GET /capabilities` at connect. Empty when the server has no
    /// such route or the read failed.
    features: Vec<String>,
    /// Set when `GET /versions/{id}` answered as a missing route (upstream without PR 108). From
    /// then on, one version comes from its item's list.
    no_version_route: AtomicBool,
}

/// One answer: status, body, and the `content-digest` header when there is one.
struct Reply {
    status: u16,
    body: Vec<u8>,
    digest: Option<String>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// The server's machine-readable refusal reason (`error.reason`).
    fn reason(&self) -> Option<String> {
        self.json()["error"]["reason"].as_str().map(str::to_string)
    }
    /// A 404 or 405 with no `error` object: the server has no such route. Every FoundryPDM
    /// handler error, a missing item or version too, answers with an `error` object.
    fn no_route(&self) -> bool {
        matches!(self.status, 404 | 405) && !self.json()["error"].is_object()
    }
}

enum Body<'a> {
    Empty,
    Json(Value),
    Bytes(&'a [u8]),
}

impl HttpServer {
    /// Check the address, then ask the server who the token belongs to. `timeout` bounds each
    /// read and write, so a dead server is [`ServerError::Unavailable`], not a hang.
    pub fn connect(url: &str, token: &str, timeout: Duration) -> Result<HttpServer> {
        let base = checked_address(url)?;
        if token.trim().is_empty() {
            return Err(ServerError::Other("no sign-in token for the PDM server".into()));
        }
        let (agent, probe) = (new_agent(timeout), new_agent(timeout.min(CHECK_WITHIN)));
        let mut server = HttpServer {
            base,
            token: token.trim().to_string(),
            agent,
            probe,
            user_id: String::new(),
            email: String::new(),
            role: std::sync::Mutex::new("viewer".into()),
            cam_projects: std::sync::Mutex::new(HashMap::new()),
            no_program_route: AtomicBool::new(false),
            features: Vec::new(),
            no_version_route: AtomicBool::new(false),
        };
        let me = server.get_json("/me")?;
        server.user_id = text(&me["user"], "id")?;
        server.email = text(&me["user"], "email")?;
        server.set_role(&me);
        // The features decide which upstream routes the agent uses. A failed read leaves none, so
        // the agent keeps its usual behavior. The route is public and gets no token.
        server.features = match read_capabilities(url, timeout.min(CHECK_WITHIN)) {
            CapabilitiesRead::Known(c) => c.features,
            CapabilitiesRead::NotOffered | CapabilitiesRead::Unknown(_) => Vec::new(),
        };
        Ok(server)
    }

    /// The holder for this computer: the signed-in user on `host`.
    pub fn holder(&self, host: &str) -> Holder {
        Holder { user: self.email.clone(), host: host.to_string() }
    }

    fn set_role(&self, me: &Value) {
        let role = me["user"]["role"].as_str().filter(|r| matches!(*r, "viewer" | "editor" | "admin")).unwrap_or("viewer");
        if let Ok(mut r) = self.role.lock() {
            *r = role.to_string();
        }
    }

    /// The signed-in user's email.
    pub fn user(&self) -> &str {
        &self.email
    }

    /// The optional features that the server listed at connect.
    pub fn features(&self) -> &[String] {
        &self.features
    }

    /// Whether the server keeps version references (`version_references`).
    fn has_references(&self) -> bool {
        self.features.iter().any(|f| f == VERSION_REFERENCES)
    }

    /// Whether the server keeps the unresolved references (`unresolved_references`).
    fn has_unresolved(&self) -> bool {
        self.features.iter().any(|f| f == UNRESOLVED_REFERENCES)
    }

    /// Whether the server keeps BOM types (`bom_types`). They go inside the references, so it needs
    /// `version_references` too.
    fn has_bom_types(&self) -> bool {
        self.features.iter().any(|f| f == BOM_TYPES)
    }

    /// Whether the server records that a check-in reported its references (`references_reported`).
    fn reports_references(&self) -> bool {
        self.features.iter().any(|f| f == REFERENCES_REPORTED)
    }

    /// The workstation to send for `holder`, after checking it is the signed-in user.
    fn acting<'h>(&self, holder: &'h Holder) -> Result<&'h str> {
        if holder.user != self.email {
            return Err(ServerError::Other(format!(
                "this agent is signed in as {}; it can't act as {}",
                self.email, holder.user
            )));
        }
        if holder.host.trim().is_empty() {
            return Err(ServerError::Other("no workstation name to check out from".into()));
        }
        Ok(&holder.host)
    }

    fn send(&self, method: &str, path: &str, body: Body<'_>) -> Result<Reply> {
        send(&self.agent, &self.base, Some(&self.token), method, path, body)
    }

    fn get_json(&self, path: &str) -> Result<Value> {
        let reply = self.send("GET", path, Body::Empty)?;
        if reply.ok() { Ok(reply.json()) } else { Err(refusal(&reply)) }
    }

    fn json_call(&self, method: &str, path: &str, body: Body<'_>) -> Result<Value> {
        let reply = self.send(method, path, body)?;
        if reply.ok() { Ok(reply.json()) } else { Err(refusal(&reply)) }
    }

    /// A call for a CAM record. An answer with no route (an empty 404 or 405) is `NoRoute`, and a
    /// 429 is `Unavailable`, so the record waits for a later send. Other refusals are as `refusal`.
    fn cam_call(&self, method: &str, path: &str, body: Body<'_>) -> Result<Value> {
        let reply = self.send(method, path, body)?;
        if reply.ok() {
            return Ok(reply.json());
        }
        if reply.no_route() {
            return Err(ServerError::NoRoute(format!("{method} {path}")));
        }
        if reply.status == 429 {
            return Err(ServerError::Unavailable(format!("the PDM server is busy (429) for {method} {path}")));
        }
        Err(refusal(&reply))
    }

    /// The setup and CAM project of a record's job and piece. The job path is the name of both.
    /// The setup is of the piece's item, because upstream refuses an event or a program of another
    /// item, and a refused record is never sent again. The agent keeps the pair for the process,
    /// else finds the newest on the server, else makes it. A setup left by an earlier send that
    /// stopped before its project is used again.
    fn cam_project(&self, job: &str, piece: &CamPieceRef, generator: Option<&str>, generator_version: Option<&str>) -> Result<(String, String)> {
        let key = (job.to_string(), piece.item.clone());
        if let Some(pair) = self.cam_projects.lock().ok().and_then(|kept| kept.get(&key).cloned()) {
            return Ok(pair);
        }
        let projects = rows(&self.cam_call("GET", "/cam-projects", Body::Empty)?, "cam_projects");
        let setups = rows(&self.cam_call("GET", "/mfg-setups", Body::Empty)?, "mfg_setups");
        let of_piece = |setup: &Value| setup["item_id"].as_str() == Some(piece.item.as_str());
        // The lists are newest first, so the first match is the newest.
        let found = projects
            .iter()
            .find(|p| p["name"].as_str() == Some(job) && setups.iter().any(|s| s["id"] == p["mfg_setup_id"] && of_piece(s)));
        let pair = match found {
            Some(p) => (text(p, "mfg_setup_id")?, text(p, "id")?),
            None => {
                let left = setups
                    .iter()
                    .find(|s| s["name"].as_str() == Some(job) && of_piece(s) && !projects.iter().any(|p| p["mfg_setup_id"] == s["id"]));
                let setup = match left {
                    Some(s) => text(s, "id")?,
                    None => {
                        let made = self.cam_call(
                            "POST",
                            "/mfg-setups",
                            Body::Json(json!({"item_id": piece.item, "file_version_id": piece.version, "name": job})),
                        )?;
                        text(&made["mfg_setup"], "id")?
                    }
                };
                let made = self.cam_call(
                    "POST",
                    "/cam-projects",
                    Body::Json(json!({"mfg_setup_id": setup, "name": job, "generator": generator, "generator_version": generator_version})),
                )?;
                (setup, text(&made["cam_project"], "id")?)
            }
        };
        if let Ok(mut kept) = self.cam_projects.lock() {
            kept.insert(key, pair.clone());
        }
        Ok(pair)
    }

    /// The inputs of a record: each post (role `post`) and a Built or Refreshed record's template
    /// (role `template`), with the id of the version that has the record's number. A number the
    /// server does not have is left out, and `warnings` gets a line for it. A second input of the
    /// same role and item is left out. At most 32.
    fn cam_inputs(&self, record: &CamRecord, warnings: &mut Vec<String>) -> Result<Vec<Value>> {
        let template = match &record.event {
            CamEvent::Built { template } | CamEvent::Refreshed { template } => template.as_ref(),
            _ => None,
        };
        let files: Vec<(&str, &CamFileRef)> = record.posts.iter().map(|f| ("post", f)).chain(template.map(|t| ("template", t))).collect();
        let mut versions: HashMap<String, Vec<Version>> = HashMap::new();
        let mut inputs = Vec::new();
        let mut used: Vec<(&str, &str)> = Vec::new();
        for (role, f) in files {
            if inputs.len() == NC_INPUTS_MAX || used.contains(&(role, f.item.as_str())) {
                continue;
            }
            if !versions.contains_key(&f.item) {
                let list = match self.cam_call("GET", &format!("/items/{}/versions", seg(&f.item)?), Body::Empty) {
                    Ok(answer) => versions_from(&f.item, &answer)?,
                    Err(ServerError::NotFound(_)) => Vec::new(),
                    Err(e) => return Err(e),
                };
                versions.insert(f.item.clone(), list);
            }
            let Some(v) = versions.get(&f.item).and_then(|list| list.iter().find(|v| v.number == f.number)) else {
                warnings.push(format!("{} version {} is not on the server", f.item, f.number));
                continue;
            };
            used.push((role, f.item.as_str()));
            inputs.push(json!({"role": role, "item_id": f.item, "file_version_id": v.id, "sha256": f.sha256}));
        }
        Ok(inputs)
    }

    /// Every NC program the server lists that has a G-code file, newest first. The job is the
    /// program's CAM project name.
    fn nc_programs(&self) -> Result<Vec<CamProgram>> {
        let programs = self.get_json("/nc-programs")?;
        let names = project_names(&self.get_json("/cam-projects")?);
        let mut list: Vec<CamProgram> = rows(&programs, "nc_programs").iter().filter_map(|p| nc_program_from(p, &names)).collect();
        list.sort_by_key(|p| std::cmp::Reverse(unix_seconds(&p.posted_at).unwrap_or(0)));
        Ok(list)
    }

    /// An item from its answer (`GET /items/{id}` or `GET /items/by-path`): the head version is
    /// the answer's `head_version`.
    fn item_at(&self, id: &str, path: &str, answer: &Value) -> Result<Item> {
        let path = project_path(path)?;
        let mut current = version_from(&answer["head_version"], id)?;
        current.links = self.links_of(&answer["head_version"])?;
        Ok(Item { id: id.to_string(), path, current, lease: lease_from(&answer["lease"])? })
    }

    /// The item at `path` when this user added it and never checked it in: an add to finish.
    fn resumable(&self, path: &ProjectPath) -> Result<Option<String>> {
        let reply = self.send("GET", &format!("/items/by-path?path={}", query(path.as_str())), Body::Empty)?;
        if !reply.ok() {
            return Ok(None);
        }
        let v = reply.json();
        let mine = v["item"]["owner_id"].as_str() == Some(self.user_id.as_str());
        if v["head_version"].is_null() && mine { Ok(Some(text(&v["item"], "id")?)) } else { Ok(None) }
    }

    /// [`Server::check_in_using`]: a check-in with its uses and an optional note for the version's history.
    #[allow(clippy::too_many_arguments)]
    fn check_in_with(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, uses: &Uses, keep_lease: bool, note: Option<&str>) -> Result<Version> {
        let host = self.acting(holder)?;
        // The item's own list, not `GET /versions/{id}`: that answer has no `item_id`, so only
        // the list shows that `base` is a version of `item`.
        let base_version = version_from(&self.version_row(item, base)?, item)?;
        if base_version.item != item {
            return Err(ServerError::Other(format!("version {base} isn't a version of item {item}")));
        }
        let v = self.get_json(&format!("/items/{}", seg(item)?))?;
        let filename = text(&v["file"], "filename")?;
        self.upload_and_check_in(item, Some((base, base_version.number)), &filename, bytes, host, uses, keep_lease, note)
    }

    /// Upload `bytes` and check them in from `base` (`(id, seq)`, none for a first version). A `note`
    /// goes in as the check-in's commit message.
    #[allow(clippy::too_many_arguments)]
    fn upload_and_check_in(
        &self,
        item: &str,
        base: Option<(&str, u32)>,
        filename: &str,
        bytes: &[u8],
        host: &str,
        uses: &Uses,
        keep_lease: bool,
        note: Option<&str>,
    ) -> Result<Version> {
        let blob = self.json_call("PUT", "/blobs", Body::Bytes(bytes))?;
        let stored = text(&blob["blob"], "sha256")?;
        let local = sha256_bytes(bytes);
        if !stored.eq_ignore_ascii_case(&local) {
            return Err(ServerError::HashMismatch { expected: local, actual: stored });
        }
        let mut body = json!({
            "sha256": stored,
            "base_version": base.map(|(_, seq)| seq),
            "filename": filename,
            "workstation": host,
            "keep_lease": keep_lease,
        });
        if let Some(note) = note {
            body["commit_message"] = json!(note);
        }
        // Upstream takes the links as `references` only with `version_references`, and the files
        // that are not in the PDM only with `unresolved_references`. Without them the body names none.
        // With `references_reported`, a design whose links read sends both lists, also when they are
        // empty, so that the server records that the uses were reported.
        let reported = uses.reported && self.reports_references();
        if self.has_references() && (!uses.links.is_empty() || reported) {
            body["references"] = references_json(&collapse_links_typed(&uses.links), self.has_bom_types());
        }
        if self.has_unresolved() && (!uses.unresolved.is_empty() || reported) {
            body["unresolved_references"] = unresolved_json(&collapse_unresolved_typed(&uses.unresolved), self.has_bom_types());
        }
        // The design's own bodies go with the BOM types, and are sent only when the server keeps them.
        if let Some(own) = uses.own_bodies.filter(|_| self.has_bom_types()) {
            body["own_bodies"] = json!(own);
        }
        // Only a list with entries can be the reason of a 422. Empty lists refuse nothing.
        let names = |key: &str| body.get(key).and_then(Value::as_array).is_some_and(|list| !list.is_empty());
        let names_references = names("references") || names("unresolved_references");
        let reply = self.send("POST", &format!("/items/{}/checkin", seg(item)?), Body::Json(body))?;
        if reply.ok() {
            let answer = reply.json();
            let id = text(&answer["version"], "id")?;
            // Upstream's reply has the id, the number and the time. The rest is what this check-in sent.
            let number = answer["version"]["seq"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| ServerError::Other("a version with no `seq`".into()))?;
            return Ok(Version {
                id,
                item: item.to_string(),
                number,
                sha256: stored,
                size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                by: Holder { user: self.email.clone(), host: host.to_string() },
                at: unix_seconds(&text(&answer["version"], "committed_at")?)?,
                links: if self.has_references() { collapse_links(&uses.links).into_iter().map(|(link, _)| link).collect() } else { Vec::new() },
                unresolved: if self.has_unresolved() { collapse_unresolved(&uses.unresolved).into_iter().map(|(entry, _)| entry).collect() } else { Vec::new() },
            });
        }
        if reply.status == 409 && reply.reason().as_deref() == Some("stale_base") {
            let current = Box::new(self.item(item)?.current);
            return Err(ServerError::StaleBase { base: base.map(|(id, _)| id.to_string()).unwrap_or_default(), current });
        }
        // A 422 on a body that names references: the server refused the references, and made no version.
        if reply.status == 422 && names_references {
            let message = reply.json()["error"]["message"].as_str().filter(|m| !m.is_empty()).map(str::to_string);
            return Err(ServerError::ReferencesRefused(message.unwrap_or_else(|| "the PDM server answered 422".into())));
        }
        Err(refusal(&reply))
    }

    /// The links of a version answer: one link for each row of `GET /versions/{id}/references`.
    /// None on a server without `version_references`, and none when `reference_items` is 0.
    fn links_of(&self, version: &Value) -> Result<Vec<Link>> {
        if !self.has_references() || version["reference_items"].as_u64() == Some(0) {
            return Ok(Vec::new());
        }
        let id = text(version, "id")?;
        let mut links = Vec::new();
        let mut offset = 0usize;
        loop {
            let v = self.get_json(&format!("/versions/{}/references?offset={offset}&limit={REFERENCE_PAGE}", seg(&id)?))?;
            let rows = v["references"].as_array().cloned().unwrap_or_default();
            for row in &rows {
                let kind = LinkKind::from_text(row["kind"].as_str().unwrap_or("model"));
                links.push(Link { item: text(row, "item_id")?, version: text(row, "version_id")?, kind, bom_type: BomType::Normal });
            }
            offset += rows.len();
            let total = usize::try_from(v["total"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
            if rows.is_empty() || offset >= total {
                return Ok(links);
            }
        }
    }

    /// The answer for version `id` in `GET /items/{id}/versions`. NotFound when the list does
    /// not have it.
    fn version_row(&self, item: &str, id: &str) -> Result<Value> {
        let answer = self.get_json(&format!("/items/{}/versions", seg(item)?))?;
        answer["versions"]
            .as_array()
            .and_then(|list| list.iter().find(|v| v["id"].as_str() == Some(id)))
            .cloned()
            .ok_or_else(|| ServerError::NotFound(format!("version {id} of item {item}")))
    }

    /// Every version of `item` from `GET /items/{id}/versions`, oldest first, each with its links.
    fn upstream_versions(&self, item: &str) -> Result<Vec<Version>> {
        let answer = self.get_json(&format!("/items/{}/versions", seg(item)?))?;
        let mut list = versions_from(item, &answer)?;
        if self.has_references() {
            let rows = answer["versions"].as_array().cloned().unwrap_or_default();
            for version in &mut list {
                if let Some(row) = rows.iter().find(|r| r["id"].as_str() == Some(version.id.as_str())) {
                    version.links = self.links_of(row)?;
                }
            }
        }
        Ok(list)
    }
}

impl Server for HttpServer {
    fn item(&self, id: &str) -> Result<Item> {
        let v = self.get_json(&format!("/items/{}", seg(id)?))?;
        let path = v["path"].as_str().ok_or_else(|| ServerError::NotFound(format!("item {id} has no project path")))?;
        v["head_version"]["id"]
            .as_str()
            .ok_or_else(|| ServerError::NotFound(format!("item {id} has no version yet")))?;
        self.item_at(id, path, &v)
    }

    fn find(&self, path: &ProjectPath) -> Result<Option<Item>> {
        let reply = self.send("GET", &format!("/items/by-path?path={}", query(path.as_str())), Body::Empty)?;
        // No such project or item: absent. Any other 404 (a proxy, an old server) is an error.
        if reply.status == 404 && matches!(reply.reason().as_deref(), Some("no_item" | "no_project")) {
            return Ok(None);
        }
        if !reply.ok() {
            return Err(refusal(&reply));
        }
        let v = reply.json();
        // Added but never checked in: absent here; `add` finishes it.
        if v["head_version"]["id"].as_str().is_none() {
            return Ok(None);
        }
        let stored = v["path"].as_str().unwrap_or(path.as_str());
        Ok(Some(self.item_at(&text(&v["item"], "id")?, stored, &v)?))
    }

    fn path_check(&self, path: &ProjectPath) -> Result<PathCheck> {
        let reply = self.send("GET", &format!("/items/by-path?path={}", query(path.as_str())), Body::Empty)?;
        if reply.ok() {
            return Ok(PathCheck::Ok);
        }
        match (reply.status, reply.reason().as_deref()) {
            (404, Some("no_item")) => Ok(PathCheck::Ok),
            (404, Some("no_project")) => Ok(PathCheck::NoProject(path.as_str().split('/').next().unwrap_or_default().to_string())),
            (400, _) => {
                // The message is read as `refusal` reads it.
                let message = reply.json()["error"]["message"].as_str().unwrap_or_default().to_string();
                Ok(PathCheck::Refused(if message.is_empty() { "the PDM server refused the path".into() } else { message }))
            }
            _ => Err(refusal(&reply)),
        }
    }

    fn version_of(&self, item: &str, id: &str) -> Result<Version> {
        // `GET /versions/{id}` (upstream PR 108) has no capability word, so its answer shows
        // whether the server has it. A missing route is remembered for this connection.
        if !self.no_version_route.load(Ordering::SeqCst) {
            let reply = self.send("GET", &format!("/versions/{}", seg(id)?), Body::Empty)?;
            let answer = reply.json();
            if reply.ok() && answer["version"].is_object() {
                let mut version = version_from(&answer["version"], item)?;
                version.links = self.links_of(&answer["version"])?;
                return Ok(version);
            }
            if reply.no_route() {
                self.no_version_route.store(true, Ordering::SeqCst);
            } else if reply.status == 404 {
                return Err(ServerError::NotFound(format!("version {id} of item {item}")));
            }
        }
        let row = self.version_row(item, id)?;
        let mut version = version_from(&row, item)?;
        version.links = self.links_of(&row)?;
        Ok(version)
    }

    fn download(&self, version: &str) -> Result<Vec<u8>> {
        let reply = self.send("GET", &format!("/versions/{}/blob", seg(version)?), Body::Empty)?;
        if !reply.ok() {
            return Err(refusal(&reply));
        }
        let expected = match reply.digest.as_deref().and_then(|d| d.strip_prefix("sha-256=")) {
            Some(d) => d.to_string(),
            None => return Err(ServerError::Other(format!("the PDM server sent no content digest for version {version}"))),
        };
        let actual = sha256_bytes(&reply.body);
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(ServerError::HashMismatch { expected, actual });
        }
        Ok(reply.body)
    }

    fn add_numbered(
        &self,
        path: &ProjectPath,
        by: &Holder,
        uses: &Uses,
        fields: &ItemFields,
        first: &mut dyn FnMut(&str) -> std::result::Result<Vec<u8>, String>,
    ) -> Result<Item> {
        let host = self.acting(by)?;
        // Without a part number the server numbers the item. Empty fields are not sent.
        let mut body = json!({ "path": path.as_str() });
        if let Some(number) = fields.part_number.as_deref().filter(|n| !n.is_empty()) {
            body["part_number"] = json!(number);
        }
        if let Some(description) = fields.description.as_deref().filter(|d| !d.is_empty()) {
            body["description"] = json!(description);
        }
        let reply = self.send("POST", "/items/by-path", Body::Json(body))?;
        let (item_id, number) = if reply.ok() {
            let answer = reply.json();
            let id = text(&answer["item"], "id")?;
            (id, answer["item"]["part_number"].as_str().unwrap_or_default().to_string())
        } else {
            match (reply.status, reply.reason().as_deref()) {
                (409, Some("path_taken")) => {
                    let id = self.resumable(path)?.ok_or_else(|| ServerError::Exists(path.clone()))?;
                    let number = self.item_fields(&id)?.part_number.unwrap_or_default();
                    (id, number)
                }
                (404, Some("no_project")) => {
                    let project = path.as_str().split('/').next().unwrap_or_default();
                    return Err(ServerError::Other(format!(
                        "project {project:?} isn't on the PDM server; projects are made in the portal first"
                    )));
                }
                _ => return Err(refusal(&reply)),
            }
        };
        // Nothing is checked out or uploaded when the bytes can't be made.
        let bytes = first(&number).map_err(ServerError::Other)?;
        self.check_out(&item_id, by)?;
        self.upload_and_check_in(&item_id, None, path.file_name(), &bytes, host, uses, false, None)?;
        self.item(&item_id)
    }

    fn add(&self, path: &ProjectPath, bytes: &[u8], by: &Holder, links: &[Link]) -> Result<Item> {
        self.add_numbered(path, by, &Uses::links(links), &ItemFields::default(), &mut |_| Ok(bytes.to_vec()))
    }

    fn item_fields(&self, item: &str) -> Result<ItemFields> {
        let v = self.get_json(&format!("/items/{}", seg(item)?))?;
        Ok(ItemFields {
            part_number: v["item"]["part_number"].as_str().map(str::to_string),
            description: v["item"]["description"].as_str().map(str::to_string),
        })
    }

    fn set_description(&self, item: &str, description: &str) -> Result<()> {
        self.json_call("PUT", &format!("/items/{}", seg(item)?), Body::Json(json!({ "description": description })))?;
        Ok(())
    }

    /// Reads up to 50 pages of 200. The server matches `q` as a substring, so the exact
    /// comparison is made here.
    fn part_number_taken(&self, number: &str) -> Result<bool> {
        for page in 1..=50 {
            let v = self.get_json(&format!("/items?q={}&include_archived=true&limit=200&page={page}", query(number)))?;
            let rows = v["items"].as_array().cloned().unwrap_or_default();
            if rows.iter().any(|row| row["part_number"].as_str() == Some(number)) {
                return Ok(true);
            }
            if v["has_more"].as_bool() != Some(true) {
                return Ok(false);
            }
        }
        Err(ServerError::Other(format!(
            "more than 10000 items match part number {number:?}; the agent can't tell whether it is taken"
        )))
    }

    fn check_out(&self, item: &str, holder: &Holder) -> Result<Lease> {
        let host = self.acting(holder)?;
        let v = self.json_call("POST", &format!("/items/{}/checkout", seg(item)?), Body::Json(json!({ "workstation": host })))?;
        Ok(Lease { holder: holder.clone(), since: unix_seconds(&text(&v["lock"], "acquired_at")?)? })
    }

    fn release(&self, item: &str, holder: &Holder) -> Result<()> {
        let host = self.acting(holder)?;
        self.json_call("DELETE", &format!("/items/{}/checkout?workstation={}", seg(item)?, query(host)), Body::Empty)?;
        Ok(())
    }

    fn release_forced(&self, item: &str, holder: &Holder) -> Result<()> {
        let host = self.acting(holder)?;
        self.json_call("DELETE", &format!("/items/{}/checkout?workstation={}&force=true", seg(item)?, query(host)), Body::Empty)?;
        Ok(())
    }

    fn audit_since(&self, since: Option<i64>) -> Result<AuditPage> {
        let path = match since {
            None => "/audit?since=0&limit=1".to_string(),
            Some(id) => format!("/audit?since={id}&limit=200"),
        };
        let reply = self.send("GET", &path, Body::Empty)?;
        if reply.no_route() {
            return Err(ServerError::NoRoute(format!("GET {path}")));
        }
        if !reply.ok() {
            return Err(refusal(&reply));
        }
        let answer = reply.json();
        match since {
            // Only the newest row id is wanted: the watch starts at now.
            None => Ok(AuditPage { rows: Vec::new(), next: audit_cursor_from(&answer["last_id"])?, more: false }),
            Some(_) => audit_page_from(&answer),
        }
    }

    fn portal_host(&self) -> Option<String> {
        host_of_address(&self.base)
    }

    fn check_in(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool) -> Result<Version> {
        self.check_in_with(item, base, bytes, holder, &Uses::links(links), keep_lease, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_in_noted(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, links: &[Link], keep_lease: bool, note: &str) -> Result<Version> {
        self.check_in_with(item, base, bytes, holder, &Uses::links(links), keep_lease, Some(note))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_in_using(&self, item: &str, base: &str, bytes: &[u8], holder: &Holder, uses: &Uses, keep_lease: bool, note: Option<&str>) -> Result<Version> {
        self.check_in_with(item, base, bytes, holder, uses, keep_lease, note)
    }

    fn items(&self) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        let mut offset = 0usize;
        loop {
            let v = self.get_json(&format!("/items/paths?offset={offset}&limit={PAGE}"))?;
            let rows = v["items"].as_array().cloned().unwrap_or_default();
            for row in &rows {
                // Items added but never checked in have no version to list.
                if row["head"].is_null() {
                    continue;
                }
                // A name made in the portal that the agent can't hold on disk (a `:` in a project
                // name, say) leaves that item out, not the whole list.
                let Ok(path) = project_path(&text(row, "path")?) else {
                    continue;
                };
                let id = text(row, "item_id")?;
                let mut current = version_from(&row["head"], &id)?;
                current.links = self.links_of(&row["head"])?;
                items.push(Item { id, path, current, lease: lease_from(&row["lock"])? });
            }
            offset += rows.len();
            let total = usize::try_from(v["total"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
            if rows.is_empty() || offset >= total {
                return Ok(items);
            }
        }
    }

    fn versions(&self, item: &str) -> Result<Vec<Version>> {
        self.upstream_versions(item)
    }

    /// A CAM record on upstream's routes. A floor edit goes to its program. A build or refresh is
    /// an event of the job's CAM project. A posted program is uploaded, then recorded as an NC
    /// program of that project. Each field is cut to upstream's limits first, because a refused
    /// record is never sent again.
    fn record_cam(&self, record: &CamRecord, program: Option<&[u8]>) -> Result<bool> {
        if let CamEvent::FloorEdit { program_record, file_name, sha256_before, sha256_after, size_after, lines, added, removed, note, os_user, file_modified } =
            &record.event
        {
            let body = json!({
                "id": record.id,
                "sha256_before": sha256_before,
                "sha256_after": sha256_after,
                "size_after": size_after,
                "lines": lines.as_ref().map(|l| l.iter().take(NC_LINES_MAX).map(|x| json!({"at": x.at, "op": x.op, "text": line_text(&x.text)})).collect::<Vec<_>>()),
                "lines_added": added,
                "lines_removed": removed,
                "note": clean(note, &['\n', '\r'], NC_TEXT_MAX),
                "noticed_at": cam_time(record.at),
                "workstation": clean(&record.workstation, &[], NC_LABEL_MAX),
                "os_user": clean(os_user, &[], NC_LABEL_MAX),
                "file_name": nc_file_name(file_name),
                "file_modified_at": file_modified.and_then(rfc3339),
            });
            let answer = self.cam_call("POST", &format!("/nc-programs/{}/floor-edits", seg(program_record)?), Body::Json(body))?;
            return Ok(answer["duplicate"].as_bool().unwrap_or(false));
        }
        let Some(piece) = &record.piece else {
            return Err(ServerError::Other("the job has no checked-in item, so the PDM cannot record it".into()));
        };
        let generator = opt(clean(&record.connector, &[], NC_GENERATOR_MAX));
        let generator_version = opt(clean(&record.connector_version, &[], NC_GENERATOR_MAX));
        let (setup, project) = self.cam_project(record.job.as_str(), piece, generator.as_deref(), generator_version.as_deref())?;
        let mut warnings = record.warnings.clone();
        let inputs = self.cam_inputs(record, &mut warnings)?;
        let answer = match &record.event {
            CamEvent::Built { .. } | CamEvent::Refreshed { .. } => {
                let event = if matches!(record.event, CamEvent::Built { .. }) { "built" } else { "refreshed" };
                let body = json!({
                    "id": record.id,
                    "event": event,
                    "item_id": piece.item,
                    "file_version_id": piece.version,
                    "sha256": piece.sha256,
                    "inputs": inputs,
                    "warnings": cam_warnings(&warnings),
                    "happened_at": cam_time(record.at),
                });
                self.cam_call("POST", &format!("/cam-projects/{}/events", seg(&project)?), Body::Json(body))?
            }
            CamEvent::Posted { program: name, sha256, router_sheet, .. } => {
                let bytes = program.ok_or_else(|| ServerError::Other("a posted program's record comes with the program".into()))?;
                let blob = self.cam_call("PUT", "/blobs", Body::Bytes(bytes))?;
                let stored = text(&blob["blob"], "sha256")?;
                if !stored.eq_ignore_ascii_case(sha256) {
                    return Err(ServerError::HashMismatch { expected: sha256.clone(), actual: stored });
                }
                // Only a machine already on the server: a new machine's kind is a shop value.
                let machine_id = match record.machines.first() {
                    Some(label) => rows(&self.cam_call("GET", "/machines", Body::Empty)?, "machines")
                        .iter()
                        .find(|m| m["name"].as_str() == Some(label.as_str()))
                        .and_then(|m| m["id"].as_str().map(str::to_string)),
                    None => None,
                };
                let body = json!({
                    "id": record.id,
                    "item_id": piece.item,
                    "file_version_id": piece.version,
                    "mfg_setup_id": setup,
                    "cam_project_id": project,
                    "machine_id": machine_id,
                    "gcode_sha256": sha256,
                    "file_name": nc_file_name(name),
                    "generator": generator,
                    "generator_version": generator_version,
                    "warnings": cam_warnings(&warnings),
                    "inputs": inputs,
                    "checks": shop_check(record),
                    "router_sheet": router_sheet,
                });
                self.cam_call("POST", "/nc-programs", Body::Json(body))?
            }
            CamEvent::FloorEdit { .. } => unreachable!("sent above"),
        };
        Ok(answer["duplicate"].as_bool().unwrap_or(false))
    }

    fn role(&self) -> Option<String> {
        Some(self.role.lock().map(|r| r.clone()).unwrap_or_else(|_| "viewer".into()))
    }

    /// Yes when the server lists `version_references`. Without it, upstream keeps no version links.
    fn keeps_links(&self) -> bool {
        self.has_references()
    }

    /// Yes when the server lists `unresolved_references`.
    fn keeps_unresolved(&self) -> bool {
        self.has_unresolved()
    }

    /// Yes when the server lists `bom_types` and `version_references`.
    fn keeps_bom_types(&self) -> bool {
        self.has_references() && self.has_bom_types()
    }

    fn cam_programs(&self, job: Option<&str>) -> Result<Vec<CamProgram>> {
        let mut list = self.nc_programs()?;
        if let Some(job) = job {
            list.retain(|p| p.job == job);
        }
        Ok(list)
    }

    /// One program: from `GET /nc-programs/{id}` (upstream PR #107), else from the list. The
    /// release fields come from the program's release log.
    fn cam_program(&self, id: &str) -> Result<CamProgram> {
        let path = format!("/nc-programs/{}", seg(id)?);
        let mut found = None;
        if !self.no_program_route.load(Ordering::SeqCst) {
            let reply = self.send("GET", &path, Body::Empty)?;
            if reply.ok() {
                let names = project_names(&self.get_json("/cam-projects")?);
                found = Some(nc_program_from(&reply.json()["nc_program"], &names).ok_or_else(|| ServerError::NotFound(format!("NC program {id} has no G-code file")))?);
            } else if reply.no_route() {
                self.no_program_route.store(true, Ordering::SeqCst);
            } else {
                return Err(refusal(&reply));
            }
        }
        let mut program = match found {
            Some(p) => p,
            None => self.nc_programs()?.into_iter().find(|p| p.id == id).ok_or_else(|| ServerError::NotFound(format!("NC program {id}")))?,
        };
        if let Ok(log) = self.get_json(&format!("{path}/releases"))
            && let Some(last) = log["releases"].as_array().and_then(|r| r.last())
        {
            program.release_by = last["by_name"].as_str().map(str::to_string);
            program.release_note = last["note"].as_str().filter(|n| !n.is_empty()).map(str::to_string);
            program.release_at = last["at"].as_str().map(str::to_string);
        }
        Ok(program)
    }

    fn cam_program_file(&self, id: &str) -> Result<Vec<u8>> {
        let reply = self.send("GET", &format!("/nc-programs/{}/file", seg(id)?), Body::Empty)?;
        if reply.ok() { Ok(reply.body) } else { Err(refusal(&reply)) }
    }

    fn nest(&self, id: &str) -> Result<NestInfo> {
        nest_info_from_detail(&self.get_json(&format!("/laser-nests/{}", seg(id)?))?)
    }

    fn nest_sheet_dxf(&self, id: &str, sheet_index: u32) -> Result<Vec<u8>> {
        let reply = self.send("GET", &format!("/laser-nests/{}/sheets/{sheet_index}/dxf", seg(id)?), Body::Empty)?;
        if reply.ok() { Ok(reply.body) } else { Err(refusal(&reply)) }
    }

    fn set_property(&self, item: &str, key: &str, value: &Value) -> Result<()> {
        let value_type = match value {
            Value::Number(_) => "number",
            Value::Bool(_) => "boolean",
            Value::String(_) => "text",
            _ => "json",
        };
        self.json_call("PUT", &format!("/items/{}/properties/{}", seg(item)?, query(key).replace('/', "%2F")), Body::Json(json!({ "value": value, "value_type": value_type })))?;
        Ok(())
    }

    fn properties(&self, item: &str) -> Result<std::collections::BTreeMap<String, Value>> {
        let v = self.get_json(&format!("/items/{}/properties", seg(item)?))?;
        let mut out = std::collections::BTreeMap::new();
        for row in v["properties"].as_array().map(Vec::as_slice).unwrap_or_default() {
            if let Some(key) = row["prop_key"].as_str() {
                out.insert(key.to_string(), row["value"].clone());
            }
        }
        Ok(out)
    }

    fn offers(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    fn queue_job(&self, kind: &str, pool: &str, payload: &Value) -> Result<AgentJob> {
        let v = self.cam_call("POST", "/jobs", Body::Json(json!({"kind": kind, "pool": pool, "payload": payload})))?;
        agent_job_from(&v["job"])
    }

    fn claim_job(&self, pool: &str, kinds: &[String], lease_seconds: u32) -> Result<Option<AgentJob>> {
        let v = self.cam_call("POST", "/jobs/claim", Body::Json(json!({"pool": pool, "kinds": kinds, "lease_seconds": lease_seconds})))?;
        if v["job"].is_null() { Ok(None) } else { agent_job_from(&v["job"]).map(Some) }
    }

    fn report_runner(&self, pool: &str, runner_id: &str, tools: Option<&Value>) -> Result<()> {
        let v = self.cam_call(
            "POST",
            "/runners/report",
            Body::Json(json!({"pool": pool, "runner_id": runner_id, "tools": tools})),
        )?;
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(ServerError::Unavailable("runner report refused".into()))
        }
    }

    fn job_progress(&self, id: &str, progress: Option<u8>, note: Option<&str>, lease_seconds: u32) -> Result<bool> {
        let mut body = json!({"lease_seconds": lease_seconds});
        if let Some(p) = progress {
            body["progress"] = json!(p);
        }
        if let Some(n) = note {
            body["note"] = json!(n);
        }
        let v = self.cam_call("POST", &format!("/jobs/{}/progress", seg(id)?), Body::Json(body))?;
        Ok(v["cancel_requested"].as_bool().unwrap_or(false))
    }

    fn finish_job(&self, id: &str, ok: bool, result: Option<&Value>, error: Option<&str>) -> Result<AgentJob> {
        let mut body = json!({"ok": ok});
        if let Some(r) = result {
            body["result"] = r.clone();
        }
        if let Some(e) = error {
            body["error"] = json!(e);
        }
        let v = self.cam_call("POST", &format!("/jobs/{}/finish", seg(id)?), Body::Json(body))?;
        agent_job_from(&v["job"])
    }

    fn job(&self, id: &str) -> Result<AgentJob> {
        let reply = self.send("GET", &format!("/jobs/{}", seg(id)?), Body::Empty)?;
        if reply.status == 404 {
            return Err(ServerError::NotFound(format!("job {id}")));
        }
        if reply.ok() { agent_job_from(&reply.json()["job"]) } else { Err(refusal(&reply)) }
    }

    /// `/me` again, within [`CHECK_WITHIN`]: a revoked or expired token is
    /// [`ServerError::SignInRefused`], a dead server [`ServerError::Unavailable`].
    fn check(&self) -> Result<()> {
        let reply = send(&self.probe, &self.base, Some(&self.token), "GET", "/me", Body::Empty)?;
        if !reply.ok() {
            return Err(refusal(&reply));
        }
        let me = reply.json();
        self.set_role(&me);
        match me["user"]["email"].as_str() {
            Some(email) if email == self.email => Ok(()),
            other => Err(ServerError::Other(format!("the PDM server now names this sign-in {other:?}, not {}", self.email))),
        }
    }
}

/// The server address, checked: `https://`, or `http://` on this computer only.
fn checked_address(url: &str) -> Result<String> {
    let base = url.trim().trim_end_matches('/').to_string();
    if base.starts_with("https://") || is_loopback_url(&base) {
        Ok(base)
    } else {
        Err(ServerError::Other(format!(
            "the PDM server address must start with https://, or be http:// on this computer: {base}"
        )))
    }
}

/// An HTTP client: TLS trusting the Windows store, no redirects, `timeout` per read and write.
fn new_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(timeout.min(Duration::from_secs(10)))
        .timeout_read(timeout)
        .timeout_write(timeout)
        .redirects(0)
        .build()
}

/// Why a request never got an answer, in words. A failed TLS handshake says what was wrong with
/// the server's certificate (an untrusted issuer, another name, run out); anything else is ureq's
/// kind with its message and cause, so no cause is dropped. Never holds the token: ureq's errors
/// name the address and the operating system's reason, not the request's headers.
fn transport_reason(kind: ureq::ErrorKind, message: Option<&str>, source: Option<&(dyn std::error::Error + 'static)>) -> String {
    if let Some(tls) = source.and_then(tls_error) {
        return tls_reason(tls);
    }
    let mut why = kind.to_string();
    for part in [message.map(str::to_string), source.map(ToString::to_string)].into_iter().flatten() {
        why.push_str(": ");
        why.push_str(&part);
    }
    why
}

/// The rustls error under a failed handshake. ureq keeps the `io::Error` rustls returned, whose
/// own `source()` skips what it wraps, so it is reached with `get_ref`.
fn tls_error<'a>(source: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    if let Some(e) = source.downcast_ref::<rustls::Error>() {
        return Some(e);
    }
    source.downcast_ref::<std::io::Error>()?.get_ref()?.downcast_ref::<rustls::Error>()
}

/// A failed handshake in words, with rustls's own text at the end for whoever looks into it.
fn tls_reason(e: &rustls::Error) -> String {
    use rustls::CertificateError as C;
    let why = match e {
        rustls::Error::InvalidCertificate(c) => match c {
            C::UnknownIssuer => "this PC doesn't trust the issuer of the server's certificate. Install the authority \
                                 that signed it as a trusted root on this PC (for a private authority, its ca.pem file)"
                .to_string(),
            C::NotValidForNameContext { expected, presented } if !presented.is_empty() => {
                let names: Vec<&str> = presented.iter().map(|n| plain_name(n)).collect();
                format!(
                    "the server's certificate is for {}, not {}. Use one of its names in this PC's server address, \
                     or make a certificate that includes this one",
                    names.join(", "),
                    expected.to_str()
                )
            }
            C::NotValidForName | C::NotValidForNameContext { .. } => {
                "the server's certificate isn't for the name in this PC's server address".to_string()
            }
            C::ExpiredContext { time, not_after } => {
                let days = time.as_secs().saturating_sub(not_after.as_secs()) / 86_400;
                format!("the server's certificate ran out {days} day(s) ago, or this PC's clock is wrong. Renew it on the server (deploy/make-cert.sh)")
            }
            C::Expired => "the server's certificate has run out, or this PC's clock is wrong. Renew it on the server (deploy/make-cert.sh)".to_string(),
            C::NotValidYet | C::NotValidYetContext { .. } => {
                "the server's certificate isn't valid yet: check this PC's date and clock".to_string()
            }
            C::Revoked => "the server's certificate has been revoked".to_string(),
            _ => "the server's certificate was refused".to_string(),
        },
        rustls::Error::InvalidMessage(_) => {
            "the answer isn't TLS: is the address's port the server's HTTPS port?".to_string()
        }
        _ => "the secure connection to the server failed".to_string(),
    };
    format!("{why} (TLS: {e})")
}

/// A name as rustls lists a certificate's names (`DnsName("pdm.example.test")`, `IpAddress(10.0.0.5)`),
/// without the wrapping.
fn plain_name(name: &str) -> &str {
    name.strip_prefix("DnsName(\"")
        .and_then(|n| n.strip_suffix("\")"))
        .or_else(|| name.strip_prefix("IpAddress(").and_then(|n| n.strip_suffix(')')))
        .unwrap_or(name)
}

/// One request to the server, with the sign-in token when there is one.
fn send(agent: &ureq::Agent, base: &str, token: Option<&str>, method: &str, path: &str, body: Body<'_>) -> Result<Reply> {
    let url = format!("{base}{path}");
    let mut request = agent.request(method, &url);
    if let Some(token) = token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let result = match body {
            Body::Empty => request.call(),
            Body::Json(v) => request.set("Content-Type", "application/json").send_bytes(v.to_string().as_bytes()),
            Body::Bytes(b) => request.set("Content-Type", "application/octet-stream").send_bytes(b),
        };
        let response = match result {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => {
                let why = transport_reason(t.kind(), t.message(), std::error::Error::source(&t));
                return Err(ServerError::Unavailable(format!("{method} {path}: {why}")));
            }
        };
        let status = response.status();
        if (300..400).contains(&status) {
            return Err(ServerError::Other(format!(
                "the PDM server answered {method} {path} with a redirect ({status}); the agent doesn't follow redirects"
            )));
        }
        let digest = response.header("content-digest").map(str::to_string);
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut body)
            .map_err(|e| ServerError::Unavailable(format!("{method} {path}: reading the answer: {e}")))?;
        if body.len() as u64 > MAX_BODY {
            return Err(ServerError::Other(format!("{method} {path}: the answer is over 2 GiB")));
        }
        Ok(Reply { status, body, digest })
    }

// ── Server capabilities ─────────────────────────────────────────────────

/// What a server says about itself (`GET /capabilities`). Each field is optional, because the
/// route is new and its answer may grow.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capabilities {
    /// The API version (`api`).
    pub api: Option<u64>,
    /// The server's version text (`version`).
    pub version: Option<String>,
    /// The optional features the server offers (`features`), sorted, with no repeats.
    pub features: Vec<String>,
}

/// The result of one read of `GET /capabilities`.
#[derive(Clone, Debug, PartialEq)]
pub enum CapabilitiesRead {
    /// The server answered with its capabilities.
    Known(Capabilities),
    /// The server has no such route (404, or 401): an older server. The agent keeps its usual
    /// behavior. A 401 counts here because the upstream route is public, so only a server without
    /// the route answers 401 to a request with no token.
    NotOffered,
    /// The read failed in another way, in words.
    Unknown(String),
}

/// Read the capabilities from a JSON answer. `None` when the answer is not a JSON object. A
/// missing or wrong-typed field gives `None` for that field, or an empty list.
pub fn capabilities_from(v: &Value) -> Option<Capabilities> {
    v.as_object()?;
    let mut features: Vec<String> = match v["features"].as_array() {
        Some(items) => items.iter().filter_map(|f| f.as_str().map(str::to_string)).collect(),
        None => Vec::new(),
    };
    features.sort();
    features.dedup();
    Some(Capabilities {
        api: v["api"].as_u64(),
        version: v["version"].as_str().map(str::to_string),
        features,
    })
}

/// Read `GET /capabilities` once. It sends no token. It never panics, and every failure is
/// text in [`CapabilitiesRead::Unknown`]. A 401 or 404 gives [`CapabilitiesRead::NotOffered`],
/// because the upstream route is public, so a 401 means a server without the route (an older
/// fork answers 401 to any unknown path when no token is sent).
pub fn read_capabilities(url: &str, timeout: Duration) -> CapabilitiesRead {
    let base = match checked_address(url) {
        Ok(base) => base,
        Err(e) => return CapabilitiesRead::Unknown(e.to_string()),
    };
    let reply = match send(&new_agent(timeout), &base, None, "GET", "/capabilities", Body::Empty) {
        Ok(reply) => reply,
        Err(e) => return CapabilitiesRead::Unknown(e.to_string()),
    };
    if reply.status == 404 || reply.status == 401 {
        return CapabilitiesRead::NotOffered;
    }
    if !reply.ok() {
        return CapabilitiesRead::Unknown(format!("GET /capabilities answered {}", reply.status));
    }
    match capabilities_from(&reply.json()) {
        Some(capabilities) => CapabilitiesRead::Known(capabilities),
        None => CapabilitiesRead::Unknown("GET /capabilities answered with no JSON object".into()),
    }
}

// ── Device sign-in (milestone M5) ───────────────────────────────────────

/// A device sign-in under way: the agent keeps `device_code` to itself and shows `user_code`.
/// Its `Debug` leaves the device code out.
#[derive(Clone)]
pub struct DeviceSignIn {
    pub device_code: String,
    pub user_code: String,
    /// How often to ask whether it was approved.
    pub interval: Duration,
    /// How long the request waits for approval.
    pub expires_in: Duration,
}

impl std::fmt::Debug for DeviceSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceSignIn")
            .field("device_code", &"<hidden>")
            .field("user_code", &self.user_code)
            .field("interval", &self.interval)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// What asking about a device sign-in found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicePoll {
    /// Not decided yet.
    Pending,
    /// Approved: the token, once.
    Signed(tokens::StoredToken),
    /// Refused in the portal.
    Denied,
    /// Expired, unknown, or already collected: start again.
    Expired,
}

/// Start a device sign-in. `client` names this agent and computer for the person approving.
pub fn start_device_sign_in(url: &str, client: &str, timeout: Duration) -> Result<DeviceSignIn> {
    let base = checked_address(url)?;
    let reply = send(&new_agent(timeout), &base, None, "POST", "/auth/device/start", Body::Json(json!({ "client": client })))?;
    if !reply.ok() {
        return Err(refusal(&reply));
    }
    let v = reply.json();
    let user_code = text(&v, "user_code")?;
    // The code goes into an address the agent builds: only the letters and dash the server uses.
    if user_code.len() > 16 || !user_code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(ServerError::Other("the server's sign-in code isn't one the agent expects".into()));
    }
    Ok(DeviceSignIn {
        device_code: text(&v, "device_code")?,
        user_code,
        interval: Duration::from_secs(v["interval"].as_u64().unwrap_or(3).clamp(1, 30)),
        expires_in: Duration::from_secs(v["expires_in"].as_u64().unwrap_or(600).min(3600)),
    })
}

/// Ask once whether the user approved the sign-in.
pub fn poll_device_sign_in(url: &str, device_code: &str, timeout: Duration) -> Result<DevicePoll> {
    let base = checked_address(url)?;
    let reply = send(&new_agent(timeout), &base, None, "POST", "/auth/device/token", Body::Json(json!({ "device_code": device_code })))?;
    if reply.ok() {
        let v = reply.json();
        return Ok(DevicePoll::Signed(tokens::StoredToken {
            token: text(&v, "token")?,
            user: text(&v["user"], "email")?,
            expires_at: v["expires_at"].as_str().map(str::to_string),
        }));
    }
    match (reply.status, reply.reason().as_deref()) {
        (409, Some("authorization_pending")) => Ok(DevicePoll::Pending),
        (403, _) => Ok(DevicePoll::Denied),
        (404, Some("expired")) => Ok(DevicePoll::Expired),
        _ => Err(refusal(&reply)),
    }
}

/// The portal address where the user approves `user_code`, built from the configured server
/// address (never from anything the server sent).
pub fn approval_address(url: &str, user_code: &str) -> Result<String> {
    Ok(format!("{}/?device={}", checked_address(url)?, query(user_code)))
}

/// Revoke `token` on the server (sign-out). A token the server no longer knows is fine.
pub fn sign_out(url: &str, token: &str, timeout: Duration) -> Result<()> {
    let base = checked_address(url)?;
    let reply = send(&new_agent(timeout), &base, Some(token), "POST", "/auth/logout", Body::Empty)?;
    if reply.ok() || reply.status == 401 { Ok(()) } else { Err(refusal(&reply)) }
}

/// Run a device sign-in to the end: start it, hand the code and the approval address to `show`,
/// then ask every `interval` until it is approved, refused or expired. A server that can't be
/// reached for a moment is asked again until the request expires. The token that comes back is
/// tried with the server (`/me`) before it is returned, and its user is the one `/me` names; if
/// that fails, the token is revoked (as far as the server can be told) rather than left live.
pub fn device_sign_in(url: &str, client: &str, timeout: Duration, show: &mut dyn FnMut(&str, &str)) -> Result<tokens::StoredToken> {
    let started = start_device_sign_in(url, client, timeout)?;
    show(&started.user_code, &approval_address(url, &started.user_code)?);
    let deadline = std::time::Instant::now() + started.expires_in;
    let expired = || ServerError::Other("the sign-in request expired before it was approved; sign in again".into());
    loop {
        std::thread::sleep(started.interval);
        let waiting = std::time::Instant::now() < deadline;
        match poll_device_sign_in(url, &started.device_code, timeout) {
            Ok(DevicePoll::Pending) | Err(ServerError::Unavailable(_)) if waiting => {}
            Ok(DevicePoll::Pending | DevicePoll::Expired) => return Err(expired()),
            Ok(DevicePoll::Denied) => return Err(ServerError::Other("the sign-in was refused in the portal".into())),
            Ok(DevicePoll::Signed(mut token)) => {
                return match HttpServer::connect(url, &token.token, timeout) {
                    Ok(server) => {
                        token.user = server.user().to_string();
                        Ok(token)
                    }
                    Err(e) => {
                        let _ = sign_out(url, &token.token, timeout);
                        Err(e)
                    }
                };
            }
            Err(e) => return Err(e),
        }
    }
}

/// Keep `token` as this computer's sign-in to `url`, replacing any earlier one, then revoke the
/// earlier token on the server. `Ok(Some(warning))` when the earlier token couldn't be revoked.
/// If `token` can't be kept, it is revoked (as far as the server can be told), not left live.
pub fn keep_sign_in(
    store: &dyn tokens::TokenStore,
    url: &str,
    token: &tokens::StoredToken,
    timeout: Duration,
) -> std::result::Result<Option<String>, String> {
    // An earlier sign-in that doesn't read is simply replaced.
    let earlier = store.get(url).ok().flatten();
    if let Err(e) = store.put(url, token) {
        return Err(match sign_out(url, &token.token, timeout) {
            Ok(()) => format!("{e}; the new sign-in was revoked, so nothing was kept"),
            Err(why) => format!("{e}; the new sign-in couldn't be revoked either ({why}); revoke it in the portal"),
        });
    }
    match earlier {
        Some(old) if old.token != token.token => match sign_out(url, &old.token, timeout) {
            Ok(()) => Ok(None),
            Err(e) => Ok(Some(format!(
                "the earlier sign-in ({}) couldn't be revoked on the server ({e}); revoke it in the portal",
                old.user
            ))),
        },
        _ => Ok(None),
    }
}

/// A nest's info from `GET /laser-nests/{id}`'s answer, `{"detail": {"nest": {...}, "sheets": [...]}}`:
/// the name, status, thickness and material from `detail.nest`, and the `sheet_index` of each
/// entry of `detail.sheets` that has a `dxf_sha`, ascending. A sheet's optional `mounts` (the
/// mounting holes the nest placed on it, from the nest manifest) rides along in `sheet_mounts`,
/// in the same order.
pub fn nest_info_from_detail(v: &Value) -> Result<NestInfo> {
    let nest = &v["detail"]["nest"];
    let mut found: Vec<(u32, Option<NestMount>)> = Vec::new();
    for sheet in v["detail"]["sheets"].as_array().ok_or_else(|| ServerError::Other("the server's answer has no `sheets`".into()))? {
        if sheet["dxf_sha"].is_null() {
            continue;
        }
        let index = sheet["sheet_index"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| ServerError::Other("a nest sheet with a DXF has no `sheet_index`".into()))?;
        let mounts = serde_json::from_value::<Option<NestMount>>(sheet["mounts"].clone())
            .ok()
            .flatten();
        found.push((index, mounts));
    }
    found.sort_unstable_by_key(|(index, _)| *index);
    Ok(NestInfo {
        id: text(nest, "id")?,
        name: text(nest, "name")?,
        status: text(nest, "status")?,
        thickness_mm: nest["thickness_mm"].as_f64(),
        material: nest["material"].as_str().map(str::to_string),
        sheet_mounts: found.iter().map(|(_, m)| m.clone()).collect(),
        sheets: found.into_iter().map(|(i, _)| i).collect(),
    })
}

/// A refusal from the server as a [`ServerError`], by status and `error.reason`.
fn refusal(reply: &Reply) -> ServerError {
    let v = reply.json();
    let message = v["error"]["message"].as_str().unwrap_or_default().to_string();
    match (reply.status, v["error"]["reason"].as_str()) {
        (409, Some("held_elsewhere")) => match lease_from(&v["lock"]) {
            Ok(Some(lease)) => ServerError::LeasedByOther(lease),
            _ => ServerError::Other(message),
        },
        (409, Some("not_checked_out")) => ServerError::NotLeased,
        (404, _) => ServerError::NotFound(if message.is_empty() { "not found on the server".into() } else { message }),
        (401, _) => ServerError::SignInRefused,
        (403, _) => ServerError::Other(format!("not allowed by the PDM server: {message}")),
        (500..=599, _) => ServerError::Unavailable(format!("server error {}: {message}", reply.status)),
        (status, _) if message.is_empty() => ServerError::Other(format!("the PDM server answered {status}")),
        _ => ServerError::Other(message),
    }
}

/// One job from the server's Job JSON. Missing text is empty. A null is none.
pub fn agent_job_from(v: &Value) -> Result<AgentJob> {
    if !v.is_object() {
        return Err(ServerError::Other("the server's answer has no job".into()));
    }
    let text_of = |key: &str| v[key].as_str().unwrap_or_default().to_string();
    let optional_text = |key: &str| v[key].as_str().map(str::to_string);
    Ok(AgentJob {
        id: text(v, "id")?,
        kind: text_of("kind"),
        pool: text_of("pool"),
        payload: v["payload"].clone(),
        status: text_of("status"),
        progress: v["progress"].as_u64().and_then(|n| u8::try_from(n).ok()),
        progress_note: text_of("progress_note"),
        last_error: text_of("last_error"),
        result: if v["result"].is_null() { None } else { Some(v["result"].clone()) },
        requested_by: optional_text("requested_by"),
        claimed_by: optional_text("claimed_by"),
        attempts: v["attempts"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
    })
}

/// A string field, or an error naming it.
fn text(v: &Value, key: &str) -> Result<String> {
    v[key].as_str().map(str::to_string).ok_or_else(|| ServerError::Other(format!("the server's answer has no `{key}`")))
}

fn project_path(path: &str) -> Result<ProjectPath> {
    ProjectPath::new(path).map_err(|e| ServerError::Other(format!("the server's path {path:?}: {e}")))
}

/// Every version in an answer of `GET /items/{id}/versions` (newest first there), oldest first.
fn versions_from(item: &str, answer: &Value) -> Result<Vec<Version>> {
    let mut list = answer["versions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|d| version_from(d, item))
        .collect::<Result<Vec<_>>>()?;
    list.sort_by_key(|v| v.number);
    Ok(list)
}

/// A version from upstream's `VersionDetail` (in `GET /items/{id}`, `GET /items/{id}/versions`
/// and the item list). It has no `item_id`, so the caller names the item. The author is
/// `author_email` when the server sends it, else `author_name`. The links come from `links_of`.
fn version_from(v: &Value, item: &str) -> Result<Version> {
    let number = v["seq"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| ServerError::Other("a version with no `seq`".into()))?;
    let size = v["size_bytes"].as_u64().ok_or_else(|| ServerError::Other("a version with no `size_bytes`".into()))?;
    Ok(Version {
        id: text(v, "id")?,
        item: v["item_id"].as_str().unwrap_or(item).to_string(),
        number,
        sha256: text(v, "sha256")?,
        size,
        by: Holder {
            user: match v["author_email"].as_str() {
                Some(email) => email.to_string(),
                None => text(v, "author_name")?,
            },
            host: v["workstation"].as_str().unwrap_or_default().to_string(),
        },
        at: unix_seconds(&text(v, "committed_at")?)?,
        links: Vec::new(),
        unresolved: Vec::new(),
    })
}

/// A lease from the server's lease shapes: `{holder: {email}, workstation, acquired_at}` or
/// `{email, workstation, acquired_at}`. Null is no lease.
fn lease_from(v: &Value) -> Result<Option<Lease>> {
    if v.is_null() {
        return Ok(None);
    }
    let email = v["holder"]["email"].as_str().or_else(|| v["email"].as_str()).ok_or_else(|| ServerError::Other("a lease with no holder".into()))?;
    Ok(Some(Lease {
        holder: Holder { user: email.to_string(), host: text(v, "workstation")? },
        since: unix_seconds(&text(v, "acquired_at")?)?,
    }))
}

/// An answer of `GET /audit`: its events as rows, and the cursor and `has_more` for the next call.
fn audit_page_from(answer: &Value) -> Result<AuditPage> {
    let events = answer["events"].as_array().ok_or_else(|| ServerError::Other("the audit answer has no `events`".into()))?;
    let rows = events.iter().map(audit_row_from).collect::<Result<Vec<_>>>()?;
    Ok(AuditPage { rows, next: audit_cursor_from(&answer["next"])?, more: answer["has_more"].as_bool().unwrap_or(false) })
}

/// One audit event. Its item is the object id, for an item row only.
fn audit_row_from(event: &Value) -> Result<AuditRow> {
    let id = audit_cursor_from(&event["id"])?;
    let item = if event["object_type"].as_str() == Some("item") { event["object_id"].as_str().map(str::to_string) } else { None };
    Ok(AuditRow { id, action: text(event, "action")?, item })
}

/// An audit row id or cursor, as a number.
fn audit_cursor_from(v: &Value) -> Result<i64> {
    v.as_i64().ok_or_else(|| ServerError::Other("the audit answer has no row id".into()))
}

/// The host name of a server address, without the port (`[::1]` keeps its brackets). None when
/// the address has no host, or carries user information.
fn host_of_address(base: &str) -> Option<String> {
    let rest = base.strip_prefix("https://").or_else(|| base.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return None;
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => format!("[{}]", v6.split(']').next().unwrap_or_default()),
        None => authority.split(':').next().unwrap_or_default().to_string(),
    };
    (!host.is_empty()).then_some(host)
}

/// Version references as the server takes them: each version once, with its occurrences and kind.
/// With `with_types`, a version with a count of a BOM type other than `normal` has `bom_types`.
fn references_json(links: &[TypedLink], with_types: bool) -> Value {
    Value::Array(
        links
            .iter()
            .map(|t| {
                let occurrences = t.count.min(MAX_OCCURRENCES);
                let mut row = json!({ "version_id": t.link.version, "occurrences": occurrences, "kind": t.link.kind.as_str() });
                if let Some(types) = bom_types_json(&t.types, occurrences).filter(|_| with_types) {
                    row["bom_types"] = types;
                }
                row
            })
            .collect(),
    )
}

/// Unresolved references as the server takes them: each name once, with its occurrences and kind.
/// `bom_types` as for [`references_json`].
fn unresolved_json(list: &[TypedUnresolved], with_types: bool) -> Value {
    Value::Array(
        list.iter()
            .map(|t| {
                let occurrences = t.count.min(MAX_OCCURRENCES);
                let mut row = json!({ "name": t.entry.name, "occurrences": occurrences, "kind": t.entry.kind.as_str() });
                if let Some(types) = bom_types_json(&t.types, occurrences).filter(|_| with_types) {
                    row["bom_types"] = types;
                }
                row
            })
            .collect(),
    )
}

/// The counts of the BOM types other than `normal`, as the server takes them, or `None` when there is
/// none. The counts go in type order and stop at `occurrences`, so their sum is never above it. The
/// `normal` uses are the rest.
fn bom_types_json(types: &BTreeMap<BomType, u32>, occurrences: u32) -> Option<Value> {
    let mut left = occurrences;
    let mut out = serde_json::Map::new();
    for (bom_type, count) in types.iter().filter(|(t, _)| !t.is_normal()) {
        let take = (*count).min(left);
        if take > 0 {
            out.insert(bom_type.as_str().to_string(), json!(take));
            left -= take;
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// Upstream's limits for CAM records (FoundryPDM `pdm-db`): characters, not bytes.
const NC_TEXT_MAX: usize = 2000;
const NC_GENERATOR_MAX: usize = 100;
const NC_FILE_NAME_MAX: usize = 255;
const NC_LABEL_MAX: usize = 200;
const NC_WARNINGS_MAX: usize = 64;
const NC_INPUTS_MAX: usize = 32;
const NC_LINES_MAX: usize = 2000;
/// The earliest time upstream takes for a CAM event or a floor edit: 2020-01-01, Unix seconds.
const NC_EARLIEST: u64 = 1_577_836_800;
/// The last second that RFC 3339 can write with a four-digit year: 9999-12-31T23:59:59Z.
const RFC3339_LAST: u64 = 253_402_300_799;

/// The rows of a list answer, `{key: [..]}`.
fn rows(v: &Value, key: &str) -> Vec<Value> {
    v[key].as_array().cloned().unwrap_or_default()
}

/// CAM project id to name, from `GET /cam-projects`.
fn project_names(v: &Value) -> HashMap<String, String> {
    rows(v, "cam_projects")
        .iter()
        .filter_map(|p| Some((p["id"].as_str()?.to_string(), p["name"].as_str()?.to_string())))
        .collect()
}

/// A program from upstream's NC program row. None when it has no G-code file. The job is its CAM
/// project's name, or `nc-program/<id>` when it has no project the agent knows.
fn nc_program_from(p: &Value, projects: &HashMap<String, String>) -> Option<CamProgram> {
    let id = p["id"].as_str()?.to_string();
    let sha256 = p["gcode_sha256"].as_str().filter(|s| !s.is_empty())?.to_string();
    let job = p["cam_project_id"].as_str().and_then(|c| projects.get(c)).cloned().unwrap_or_else(|| format!("nc-program/{id}"));
    let program = p["file_name"].as_str().filter(|s| !s.trim().is_empty()).map_or_else(|| format!("{id}.nc"), str::to_string);
    let released_at = p["released_at"].as_str().map(str::to_string);
    let release_state = if p["released"].as_bool().unwrap_or(false) {
        Some("released".to_string())
    } else if released_at.is_some() {
        Some("withdrawn".to_string())
    } else {
        None
    };
    Some(CamProgram {
        id,
        job,
        program,
        sha256,
        size: 0,
        piece_number: None,
        posts: Vec::new(),
        release_state,
        release_by: None,
        release_at: released_at,
        release_note: None,
        outdated: p["outdated"].as_bool().unwrap_or(false),
        posted_by: String::new(),
        posted_at: p["created_at"].as_str().unwrap_or_default().to_string(),
    })
}

/// At most `max` characters of `s`, cut on a character boundary.
fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// `s` without control characters (except those in `keep`), trimmed, at most `max` characters.
fn clean(s: &str, keep: &[char], max: usize) -> String {
    let kept: String = s.chars().filter(|c| !c.is_control() || keep.contains(c)).collect();
    cut(kept.trim(), max).trim_end().to_string()
}

/// None for an empty text.
fn opt(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// A changed line of a floor edit: no control character except a tab, at most 2000 characters.
fn line_text(s: &str) -> String {
    cut(&s.chars().filter(|c| !c.is_control() || *c == '\t').collect::<String>(), NC_TEXT_MAX)
}

/// The warnings as upstream takes them: no empty one, at most 2000 characters each, no control
/// character except a line break, and at most 64. If there are more, the 64th says how many more
/// were not sent.
fn cam_warnings(warnings: &[String]) -> Vec<String> {
    let mut out: Vec<String> = warnings.iter().map(|w| clean(w, &['\n', '\r'], NC_TEXT_MAX)).filter(|w| !w.is_empty()).collect();
    if out.len() > NC_WARNINGS_MAX {
        let more = out.len() - (NC_WARNINGS_MAX - 1);
        out.truncate(NC_WARNINGS_MAX - 1);
        out.push(format!("{more} more warnings were not sent"));
    }
    out
}

/// A file name for upstream: the last part of `path`, with no control character, at most 255
/// characters. None when nothing is left.
fn nc_file_name(path: &str) -> Option<String> {
    let last = path.rsplit(['/', '\\']).next().unwrap_or(path);
    opt(clean(last, &[], NC_FILE_NAME_MAX))
}

/// `at` when upstream takes it (from 2020-01-01 to one day ahead), else now.
fn cam_time(at: u64) -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if at < NC_EARLIEST || at > now + 86_400 { now } else { at }
}

/// Unix seconds as an RFC 3339 UTC time (`2026-12-08T10:00:00Z`). None after year 9999.
fn rfc3339(secs: u64) -> Option<String> {
    if secs > RFC3339_LAST {
        return None;
    }
    let secs = i64::try_from(secs).ok()?;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    Some(format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60))
}

/// The detail of a passed shop-file check: "Checked 1 shop file." or "Checked N shop files.".
fn checked_shop_files(count: usize) -> String {
    if count == 1 { "Checked 1 shop file.".to_string() } else { format!("Checked {count} shop files.") }
}

/// The shop-file check of a posted program, as an NC program check (`shop_files`). None when the
/// agent had no shop folder, so a user without the shop check never needs an acknowledge. It
/// failed when the agent could not confirm that a shop file is the newest version.
fn shop_check(record: &CamRecord) -> Value {
    if !record.shop_checked {
        return json!([]);
    }
    let passed = record.warnings.is_empty();
    let detail = if passed { checked_shop_files(record.posts.len()) } else { record.warnings.join("\n") };
    json!([{"name": "shop_files", "passed": passed, "detail": clean(&detail, &['\n', '\r'], NC_TEXT_MAX)}])
}

/// An id for a URL path: the server's ids are UUIDs, so anything else is refused here.
fn seg(id: &str) -> Result<&str> {
    let ok = id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if ok { Ok(id) } else { Err(ServerError::NotFound(format!("{id:?} isn't a PDM server id"))) }
}

/// Percent-encode a query value (`/` stays as it is).
fn query(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Unix seconds from the server's RFC 3339 UTC time, `2026-11-24T15:01:58.409457Z`.
fn unix_seconds(time: &str) -> Result<u64> {
    let bad = || ServerError::Other(format!("the server's time {time:?} isn't RFC 3339 UTC"));
    let (date, rest) = time.split_once('T').ok_or_else(bad)?;
    let clock = rest.trim_end_matches('Z').trim_end_matches("+00:00");
    let clock = clock.split('.').next().unwrap_or(clock);
    let num = |s: Option<&str>| s.and_then(|x| x.parse::<i64>().ok()).ok_or_else(bad);
    let mut d = date.splitn(3, '-');
    let (y, m, day) = (num(d.next())?, num(d.next())?, num(d.next())?);
    let mut c = clock.splitn(3, ':');
    let (h, min, s) = (num(c.next())?, num(c.next())?, num(c.next())?);
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + min * 60 + s).map_err(|_| bad())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pdm_agent_core::server::{NestMountHole, Unresolved};

    #[test]
    fn capabilities_read_the_full_answer() {
        let v = json!({ "api": 1, "version": "0.1.0", "features": ["company_sign_in", "events_stream", "laser_nests", "nc_programs"] });
        assert_eq!(
            capabilities_from(&v),
            Some(Capabilities {
                api: Some(1),
                version: Some("0.1.0".into()),
                features: vec!["company_sign_in".into(), "events_stream".into(), "laser_nests".into(), "nc_programs".into()],
            })
        );
    }

    #[test]
    fn capabilities_skip_non_strings_and_repeats() {
        let v = json!({ "features": ["b", 1, "a", "b"] });
        assert_eq!(capabilities_from(&v).unwrap().features, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn capabilities_missing_features_is_empty() {
        let c = capabilities_from(&json!({ "api": 1 })).unwrap();
        assert!(c.features.is_empty());
        assert_eq!(c.api, Some(1));
        assert_eq!(c.version, None);
    }

    #[test]
    fn capabilities_api_as_a_string_is_none() {
        assert_eq!(capabilities_from(&json!({ "api": "1" })).unwrap().api, None);
    }

    #[test]
    fn capabilities_of_a_json_array_is_none() {
        assert_eq!(capabilities_from(&json!([1, 2, 3])), None);
    }

    #[test]
    fn times() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(unix_seconds("2026-11-24T15:01:58.409457Z").unwrap(), 1_795_532_518);
        assert_eq!(unix_seconds("2000-02-29T12:00:00+00:00").unwrap(), 951_825_600);
        assert!(unix_seconds("yesterday").is_err());
    }

    /// A failed handshake as ureq hands it over: the `io::Error` rustls returned, wrapping the
    /// rustls error.
    fn handshake(e: rustls::Error) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, e)
    }

    fn reason(e: rustls::Error) -> String {
        let io = handshake(e);
        transport_reason(ureq::ErrorKind::ConnectionFailed, Some("tls connection init failed"), Some(&io))
    }

    #[test]
    fn certificate_problems_are_named() {
        use rustls::CertificateError as C;
        use rustls::pki_types::{ServerName, UnixTime};
        use std::time::Duration;

        let untrusted = reason(C::UnknownIssuer.into());
        assert!(untrusted.starts_with("this PC doesn't trust the issuer of the server's certificate"), "{untrusted}");
        assert!(untrusted.contains("ca.pem") && untrusted.contains("UnknownIssuer"), "{untrusted}");

        let wrong_name = reason(
            C::NotValidForNameContext {
                expected: ServerName::try_from("10.0.0.9").unwrap(),
                presented: vec!["DnsName(\"pdm.example.test\")".into(), "IpAddress(10.0.0.5)".into()],
            }
            .into(),
        );
        assert!(wrong_name.starts_with("the server's certificate is for pdm.example.test, 10.0.0.5, not 10.0.0.9."), "{wrong_name}");
        let no_names = reason(C::NotValidForName.into());
        assert!(no_names.starts_with("the server's certificate isn't for the name"), "{no_names}");

        let day = Duration::from_secs(86_400);
        let expired = reason(
            C::ExpiredContext {
                time: UnixTime::since_unix_epoch(day * 400),
                not_after: UnixTime::since_unix_epoch(day * 397),
            }
            .into(),
        );
        assert!(expired.starts_with("the server's certificate ran out 3 day(s) ago, or this PC's clock is wrong"), "{expired}");
        assert!(reason(C::Expired.into()).starts_with("the server's certificate has run out"));
        let early = reason(
            C::NotValidYetContext { time: UnixTime::since_unix_epoch(day), not_before: UnixTime::since_unix_epoch(day * 2) }.into(),
        );
        assert!(early.starts_with("the server's certificate isn't valid yet"), "{early}");
        assert!(reason(C::Revoked.into()).starts_with("the server's certificate has been revoked"));
        assert!(reason(C::BadSignature.into()).starts_with("the server's certificate was refused (TLS: "));
        assert!(
            reason(rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType)).starts_with("the answer isn't TLS")
        );
        assert!(reason(rustls::Error::HandshakeNotComplete).starts_with("the secure connection to the server failed (TLS: "));
    }

    #[test]
    fn other_transport_failures_keep_their_cause() {
        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused by the test");
        assert_eq!(
            transport_reason(ureq::ErrorKind::ConnectionFailed, Some("Connect error"), Some(&refused)),
            "Connection Failed: Connect error: refused by the test"
        );
        assert_eq!(transport_reason(ureq::ErrorKind::Dns, None, None), "Dns Failed");
        // An io::Error that wraps something other than rustls is just its text.
        let other = std::io::Error::other("not TLS");
        assert_eq!(transport_reason(ureq::ErrorKind::Io, None, Some(&other)), "Network Error: not TLS");
    }

    #[test]
    fn certificate_names_unwrapped() {
        assert_eq!(plain_name("DnsName(\"pdm.example.test\")"), "pdm.example.test");
        assert_eq!(plain_name("IpAddress(10.0.0.5)"), "10.0.0.5");
        assert_eq!(plain_name("DirectoryName"), "DirectoryName");
    }

    #[test]
    fn query_values() {
        assert_eq!(query("Job 12/Sub A/part-1.sc"), "Job%2012/Sub%20A/part-1.sc");
        assert_eq!(query("a&b=c#d"), "a%26b%3Dc%23d");
        assert_eq!(query("Ölmühle"), "%C3%96lm%C3%BChle");
    }

    #[test]
    fn ids_are_uuids() {
        assert!(seg("0017490e-f7fe-44f4-bedf-3966f109445c").is_ok());
        assert!(seg("../me").is_err());
        assert!(seg("0017490e-f7fe-44f4-bedf-3966f109445c/blob").is_err());
    }

    #[test]
    fn repeated_links_become_occurrences() {
        let l = |v: &str| Link { item: "i".into(), version: v.into(), kind: LinkKind::Model, bom_type: BomType::Normal };
        assert_eq!(
            references_json(&collapse_links_typed(&[l("a"), l("b"), l("a")]), false),
            json!([{ "version_id": "a", "occurrences": 2, "kind": "model" }, { "version_id": "b", "occurrences": 1, "kind": "model" }])
        );
    }

    #[test]
    fn occurrences_stop_at_the_servers_limit() {
        let l = Link { item: "i".into(), version: "a".into(), kind: LinkKind::Model, bom_type: BomType::Normal };
        let u = Unresolved { name: "x.dxf".into(), kind: LinkKind::Model, bom_type: BomType::Normal };
        let typed = |link: Link, count: u32| TypedLink { link, count, types: BTreeMap::new() };
        assert_eq!(references_json(&[typed(l.clone(), 1_000_000)], false)[0]["occurrences"], json!(1_000_000));
        assert_eq!(references_json(&[typed(l, 1_000_001)], false)[0]["occurrences"], json!(1_000_000));
        let typed_u = TypedUnresolved { entry: u, count: u32::MAX, types: BTreeMap::new() };
        assert_eq!(unresolved_json(&[typed_u], false)[0]["occurrences"], json!(1_000_000));
    }

    #[test]
    fn bom_type_counts_stop_at_the_occurrences_in_type_order() {
        let types = BTreeMap::from([(BomType::Normal, 1), (BomType::Phantom, 5), (BomType::Reference, 4), (BomType::Purchased, 3)]);
        // Six uses: phantom 5 and reference 1. Normal is never sent, and purchased does not fit.
        assert_eq!(bom_types_json(&types, 6), Some(json!({ "phantom": 5, "reference": 1 })));
        assert_eq!(bom_types_json(&BTreeMap::from([(BomType::Normal, 4)]), 4), None);
        assert_eq!(bom_types_json(&BTreeMap::new(), 4), None);
        // A count cut to the limit of occurrences keeps the sum at or below it.
        let big = BTreeMap::from([(BomType::Phantom, 1_000_000), (BomType::Purchased, 5)]);
        assert_eq!(bom_types_json(&big, 1_000_000), Some(json!({ "phantom": 1_000_000 })));
    }

    #[test]
    fn a_nest_answer_maps_to_its_info_and_its_sheets() {
        let v = json!({"detail": {
            "nest": {"id": "7d3c0a52-1b2e-4f9a-9c41-5a6b7c8d9e0f", "name": "Panel A", "status": "completed", "thickness_mm": 18.0, "material": "Birch ply"},
            "sheets": [
                {"sheet_index": 2, "dxf_sha": "c3"},
                {"sheet_index": 0, "dxf_sha": null},
                {"sheet_index": 1, "dxf_sha": "b2"}
            ]
        }});
        let info = nest_info_from_detail(&v).unwrap();
        assert_eq!(info.id, "7d3c0a52-1b2e-4f9a-9c41-5a6b7c8d9e0f");
        assert_eq!(info.name, "Panel A");
        assert_eq!(info.status, "completed");
        assert_eq!(info.thickness_mm, Some(18.0));
        assert_eq!(info.material.as_deref(), Some("Birch ply"));
        // Sheet 0 has no DXF, so it is left out; the rest come out ascending.
        assert_eq!(info.sheets, vec![1, 2]);
        assert_eq!(info.sheet_mounts, vec![None, None], "a sheet without `mounts` places no holes");
    }

    #[test]
    fn a_nest_answer_carries_the_mounts_the_nest_placed_on_its_sheets() {
        let v = json!({"detail": {
            "nest": {"id": "n-3", "name": "Panel C", "status": "completed", "thickness_mm": 18.0, "material": "Birch ply"},
            "sheets": [
                {"sheet_index": 1, "dxf_sha": "b2", "mounts": {
                    "layer": "MOUNT",
                    "holes": [{"x": 20.0, "y": 20.0, "diameter_mm": 8.0}],
                    "achieved_clearance_mm": 12.5,
                    "enough_room": true,
                    "note": null,
                }},
                {"sheet_index": 0, "dxf_sha": "a1"},
                {"sheet_index": 2, "dxf_sha": "c3", "mounts": {
                    "holes": [{"x": 30.0, "y": 40.0, "diameter_mm": 10.0}],
                    "achieved_clearance_mm": null,
                    "enough_room": false,
                    "note": "the nest leaves no room for a mounting hole",
                }}
            ]
        }});
        let info = nest_info_from_detail(&v).unwrap();
        // The mounts ride along in the sheets' (ascending) order; the extra `layer` key is no news.
        assert_eq!(info.sheets, vec![0, 1, 2]);
        assert_eq!(info.sheet_mounts[0], None, "a sheet without a `mounts` entry places no holes");
        assert_eq!(
            info.sheet_mounts[1],
            Some(NestMount {
                outside_tool_diameter_mm: None,
                holes: vec![NestMountHole { x: 20.0, y: 20.0, diameter_mm: 8.0 }],
                achieved_clearance_mm: Some(12.5),
                enough_room: true,
                note: None,
            })
        );
        assert_eq!(
            info.sheet_mounts[2],
            Some(NestMount {
                outside_tool_diameter_mm: None,
                holes: vec![NestMountHole { x: 30.0, y: 40.0, diameter_mm: 10.0 }],
                achieved_clearance_mm: None,
                enough_room: false,
                note: Some("the nest leaves no room for a mounting hole".into()),
            })
        );
    }

    #[test]
    fn an_audit_answer_maps_item_rows_and_keeps_the_cursor() {
        let v = json!({
            "events": [
                {"id": 7, "action": "item.checkout", "object_type": "item", "object_id": "5f1c2d3e-0000-4000-8000-000000000001", "at": "2026-12-10T09:00:00Z"},
                {"id": 8, "action": "project.create", "object_type": "project", "object_id": "5f1c2d3e-0000-4000-8000-000000000002", "at": "2026-12-10T09:01:00Z"},
                {"id": 9, "action": "settings.update", "object_type": null, "object_id": null, "at": "2026-12-10T09:02:00Z"}
            ],
            "last_id": 9,
            "has_more": true,
            "next": 9
        });
        let page = audit_page_from(&v).unwrap();
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0], AuditRow { id: 7, action: "item.checkout".into(), item: Some("5f1c2d3e-0000-4000-8000-000000000001".into()) });
        assert_eq!(page.rows[1].item, None, "a row about a project is no item row");
        assert_eq!(page.rows[2].item, None);
        assert_eq!((page.next, page.more), (9, true));
    }

    #[test]
    fn an_audit_answer_without_events_is_refused() {
        assert!(audit_page_from(&json!({"next": 3, "has_more": false})).is_err());
        assert!(audit_page_from(&json!({"events": [], "has_more": false})).is_err(), "the cursor is needed");
    }

    #[test]
    fn the_host_of_a_server_address_has_no_port() {
        assert_eq!(host_of_address("https://pdm.example.test:8443/api").as_deref(), Some("pdm.example.test"));
        assert_eq!(host_of_address("http://127.0.0.1:18090").as_deref(), Some("127.0.0.1"));
        assert_eq!(host_of_address("http://[::1]:18090").as_deref(), Some("[::1]"));
        assert_eq!(host_of_address("ftp://pdm.example.test"), None);
        assert_eq!(host_of_address("https://user@pdm.example.test"), None);
    }

    #[test]
    fn null_thickness_and_material_stay_none() {
        let v = json!({"detail": {
            "nest": {"id": "n-2", "name": "Panel B", "status": "completed", "thickness_mm": null, "material": null},
            "sheets": [{"sheet_index": 0, "dxf_sha": "a1"}]
        }});
        let info = nest_info_from_detail(&v).unwrap();
        assert_eq!(info.thickness_mm, None);
        assert_eq!(info.material, None);
        assert_eq!(info.sheets, vec![0]);
    }

    #[test]
    fn a_nest_answer_without_its_parts_is_refused() {
        assert!(nest_info_from_detail(&json!({"detail": {"sheets": []}})).is_err(), "no nest");
        assert!(nest_info_from_detail(&json!({"detail": {"nest": {"name": "N", "status": "completed"}, "sheets": []}})).is_err(), "no id");
    }

    #[test]
    fn cam_texts_are_cut_to_upstreams_limits() {
        assert_eq!(cut("aéb", 2), "aé");
        assert_eq!(clean("  a\u{7}b\nc  ", &['\n'], 10), "ab\nc");
        assert_eq!(clean("x".repeat(3000).as_str(), &[], NC_TEXT_MAX).chars().count(), 2000);
        assert_eq!(line_text("\tG0\u{1}X1"), "\tG0X1");
        assert_eq!(nc_file_name("CAM/Job/Plate.sbp").as_deref(), Some("Plate.sbp"));
        assert_eq!(nc_file_name("C:\\out\\Plate.sbp").as_deref(), Some("Plate.sbp"));
        assert_eq!(nc_file_name(&format!("CAM/{}", "é".repeat(300))).map(|n| n.chars().count()), Some(255));
        assert_eq!(nc_file_name("CAM/"), None);
        let many: Vec<String> = (0..70).map(|n| format!("w{n}")).collect();
        let sent = cam_warnings(&many);
        assert_eq!(sent.len(), 64);
        assert_eq!(sent[62], "w62");
        assert_eq!(sent[63], "7 more warnings were not sent");
        assert_eq!(cam_warnings(&[" ".into(), "ok".into()]), vec!["ok".to_string()]);
        assert_eq!(cam_time(1_765_188_000), 1_765_188_000);
        assert!(cam_time(5) > NC_EARLIEST);
        assert!(cam_time(u64::MAX / 2) < u64::MAX / 2);
        assert_eq!(rfc3339(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(rfc3339(1_765_188_000).as_deref(), Some("2025-12-08T10:00:00Z"));
        assert_eq!(rfc3339(RFC3339_LAST + 1), None);
    }

    #[test]
    fn one_checked_shop_file_is_named_in_the_singular() {
        assert_eq!(checked_shop_files(1), "Checked 1 shop file.");
    }

    #[test]
    fn two_checked_shop_files_are_named_in_the_plural() {
        assert_eq!(checked_shop_files(2), "Checked 2 shop files.");
    }

    #[test]
    fn a_full_job_answer_maps_to_an_agent_job() {
        let v = json!({"job": {
            "id": "9b1f0c3e-2d4a-4e6b-8f7a-1c2d3e4f5a6b", "kind": "cam.build", "pool": "cam",
            "payload": {"piece": "Parts/Box.sc", "version": 3},
            "status": "done", "progress": 100, "progress_note": "Posted",
            "last_error": "", "result": {"job": "CAM/Parts/Box/Box.camproj"},
            "requested_by": "designer@example.test", "claimed_by": "runner@example.test",
            "attempts": 2, "max_attempts": 3, "cancel_requested": false, "runner": "agent",
            "lease_until": null, "created_at": "2026-12-10T08:00:00Z"
        }});
        let job = agent_job_from(&v["job"]).unwrap();
        assert_eq!(job.id, "9b1f0c3e-2d4a-4e6b-8f7a-1c2d3e4f5a6b");
        assert_eq!((job.kind.as_str(), job.pool.as_str(), job.status.as_str()), ("cam.build", "cam", "done"));
        assert_eq!(job.payload, json!({"piece": "Parts/Box.sc", "version": 3}));
        assert_eq!(job.progress, Some(100));
        assert_eq!(job.progress_note, "Posted");
        assert_eq!(job.result, Some(json!({"job": "CAM/Parts/Box/Box.camproj"})));
        assert_eq!(job.requested_by.as_deref(), Some("designer@example.test"));
        assert_eq!(job.claimed_by.as_deref(), Some("runner@example.test"));
        assert_eq!(job.attempts, 2);
        assert!(job.is_final());
    }

    #[test]
    fn a_job_answer_with_nulls_keeps_none_and_empty_text() {
        let v = json!({"job": {
            "id": "7c", "kind": "cam.sheet", "pool": "cam", "payload": {},
            "status": "queued", "progress": null, "progress_note": null, "last_error": null,
            "result": null, "requested_by": null, "claimed_by": null, "attempts": 0
        }});
        let job = agent_job_from(&v["job"]).unwrap();
        assert_eq!(job.progress, None);
        assert_eq!((job.progress_note.as_str(), job.last_error.as_str()), ("", ""));
        assert_eq!(job.result, None);
        assert_eq!((job.requested_by.as_deref(), job.claimed_by.as_deref()), (None, None));
        assert!(!job.is_final());
    }

    #[test]
    fn a_job_answer_without_an_id_is_refused() {
        assert!(agent_job_from(&json!({"kind": "cam.build", "status": "queued"})).is_err());
        assert!(agent_job_from(&Value::Null).is_err());
    }

    #[test]
    fn a_progress_number_out_of_range_is_not_kept() {
        let v = json!({"id": "x", "progress": 300, "attempts": -1});
        let job = agent_job_from(&v).unwrap();
        assert_eq!((job.progress, job.attempts), (None, 0));
    }
}
