// The two local WhatsApp gateways Coucou can talk to (port of WhatsAppProvider.swift). Each call
// goes to the URL set in Settings (127.0.0.1 by default) and nowhere else: no redirect, no proxy,
// no cookie, every answer read with a ceiling. Nothing of a message is logged.

use std::time::{Duration, Instant};

use reqwest::{Method, Url};
use serde_json::{json, Value};

use super::gateway::{self, gowa, openwa, Kind, Link, Status};
use super::model::{self, Message};

/// Ceiling for one answer of the gateway (a QR PNG is about 2 KB, a page of messages a few).
const MAX_ANSWER: usize = 2 * 1024 * 1024;

/// Cooldown and ceiling for automatic `POST /devices/{id}/reconnect` attempts.
const RECONNECT_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_RECONNECT_ATTEMPTS: u32 = 3;
/// Max pages scanned when enumerating `GET /devices?limit=100&offset=…`.
const MAX_DEVICE_PAGES: usize = 5;
const DEVICE_PAGE_LIMIT: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaError {
    /// Nothing answers at that URL.
    Unreachable,
    /// Wrong user:pass (GOWA) or API key (OpenWA).
    Unauthorized,
    /// The gateway answered with an error (its own message, never a message's content).
    Refused(String),
    /// WhatsApp isn't linked yet.
    NotLoggedIn,
    /// GOWA reported `DEVICE_ALREADY_EXISTS` and reconciliation could not adopt the device.
    DeviceExists,
    /// The gateway returned a response schema this version of Coucou does not recognize.
    IncompatibleApi(String),
}

/// Percent-encodes one path segment (letters, digits and `-._~@` kept).
pub fn path_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The gateway's address as typed: http(s), a host, no `user:pass@`, nothing after the path.
pub fn parse_base(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(url)
}

/// `base`'s path + `path`, the query added; None when the result left the gateway.
pub fn endpoint(base: &Url, path: &str, query: &[(&str, String)]) -> Option<Url> {
    let mut url = base.clone();
    let prefix = base.path().trim_matches('/');
    let full = if prefix.is_empty() { path.to_string() } else { format!("/{prefix}{path}") };
    url.set_path(&full);
    url.set_query(None);
    url.set_fragment(None);
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    (url.host_str() == base.host_str() && url.port_or_known_default() == base.port_or_known_default()).then_some(url)
}

/// HTTP to the gateway: never a redirect, never a proxy, nothing kept between calls.
pub struct Http {
    base: Url,
    headers: Vec<(&'static str, String)>,
    client: reqwest::Client,
}

impl Http {
    pub fn new(base: Url, headers: Vec<(&'static str, String)>) -> Result<Http, WaError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| WaError::Unreachable)?;
        Ok(Http { base, headers, client })
    }

    pub async fn call_with_headers(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        extra_headers: &[(&str, &str)],
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(Vec<u8>, u16), WaError> {
        let url = endpoint(&self.base, path, query).ok_or(WaError::Unreachable)?;
        let mut req = self.client.request(method, url.clone()).timeout(timeout).header("Accept", "application/json");
        for (k, v) in &self.headers {
            req = req.header(*k, v);
        }
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(body) = body {
            req = req.header("Content-Type", "application/json").body(body.to_string());
        }
        let response = req.send().await.map_err(|_| WaError::Unreachable)?;
        // Second lock: an answer from anywhere but the gateway is not one.
        if response.url().host_str() != url.host_str() || response.url().port_or_known_default() != url.port_or_known_default() {
            return Err(WaError::Unreachable);
        }
        let code = response.status().as_u16();
        let data = crate::net::read_capped(response, MAX_ANSWER).await.map_err(|_| WaError::Unreachable)?;
        Ok((data, code))
    }

    pub async fn call(&self, method: Method, path: &str, query: &[(&str, String)], body: Option<Value>, timeout: Duration) -> Result<(Vec<u8>, u16), WaError> {
        self.call_with_headers(method, path, query, &[], body, timeout).await
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<(Vec<u8>, u16), WaError> {
        self.call(Method::GET, path, query, None, Duration::from_secs(10)).await
    }
}

fn basic_auth(credential: &str) -> String {
    format!("Basic {}", gateway::base64(credential.as_bytes()))
}

/// Cached GOWA device id and reconnect backoff state.
#[derive(Default)]
pub struct GowaState {
    pub id: Option<String>,
    pub last_reconnect: Option<Instant>,
    pub reconnect_attempts: u32,
}

/// Either gateway, behind one face.
pub enum Provider {
    Gowa {
        http: Http,
        device: tokio::sync::Mutex<GowaState>,
        /// Serializes device listing, reconciliation, and creation so concurrent calls never race.
        init_lock: tokio::sync::Mutex<()>,
    },
    Openwa { http: Http, session: tokio::sync::Mutex<Option<String>> },
}

/// A QR to show: a `data:image/png;base64,…` URL and how long it stays valid.
pub struct Qr {
    pub data_url: String,
    pub seconds: u64,
}

impl Provider {
    pub fn new(kind: Kind, base: Url, credential: Option<String>) -> Result<Provider, WaError> {
        let credential = credential.filter(|c| !c.is_empty());
        Ok(match kind {
            Kind::Gowa => {
                let headers = credential.filter(|c| c.contains(':')).map(|c| vec![("Authorization", basic_auth(&c))]).unwrap_or_default();
                Provider::Gowa {
                    http: Http::new(base, headers)?,
                    device: Default::default(),
                    init_lock: Default::default(),
                }
            }
            Kind::Openwa => {
                let headers = credential.map(|c| vec![("X-API-Key", c)]).unwrap_or_default();
                Provider::Openwa { http: Http::new(base, headers)?, session: Default::default() }
            }
        })
    }

    // ── GOWA ──

    fn gowa_check(data: &[u8], code: u16) -> Result<(), WaError> {
        let err_code = gowa::error_code(data);
        if code == 401 && err_code.as_deref() != Some("AUTHENTICATION_ERROR") {
            return Err(WaError::Unauthorized);
        }
        if code == 401 {
            return Err(WaError::NotLoggedIn);
        }
        if err_code.as_deref() == Some("DEVICE_ALREADY_EXISTS") {
            return Err(WaError::DeviceExists);
        }
        if !(200..300).contains(&code) {
            return Err(WaError::Refused(err_code.unwrap_or_else(|| format!("HTTP {code}"))));
        }
        Ok(())
    }

    async fn gowa_list_devices(http: &Http) -> Result<Vec<gowa::Device>, WaError> {
        let mut all = Vec::new();
        let mut offset = 0usize;
        for _ in 0..MAX_DEVICE_PAGES {
            let query = [
                ("limit", DEVICE_PAGE_LIMIT.to_string()),
                ("offset", offset.to_string()),
            ];
            let (data, code) = http.get("/devices", &query).await?;
            Self::gowa_check(&data, code)?;
            let page = gowa::devices_page(&data).ok_or_else(|| WaError::IncompatibleApi("GET /devices".into()))?;
            let count = page.items.len();
            all.extend(page.items);
            let done = match page.total {
                Some(total) => all.len() >= total || count == 0,
                None => count < DEVICE_PAGE_LIMIT,
            };
            if done {
                break;
            }
            offset += count;
        }
        Ok(all)
    }

    async fn gowa_verify_status(
        http: &Http,
        state: &tokio::sync::Mutex<GowaState>,
        id: &str,
        list_state: Option<&str>,
        fallback_jid: Option<String>,
    ) -> Result<Status, WaError> {
        let path = format!("/devices/{}/status", path_component(id));
        let (data, code) = http.get(&path, &[]).await?;
        // Older GOWA v9 builds may not expose `/devices/{id}/status`.
        if code == 404 || code == 405 {
            if gowa::error_code(&data).as_deref() == Some("DEVICE_NOT_FOUND") {
                state.lock().await.id = None;
                return Err(WaError::Refused("DEVICE_NOT_FOUND".into()));
            }
            return Ok(gowa::status_from_device_fields(list_state, fallback_jid));
        }
        Self::gowa_check(&data, code)?;
        let Some(ds) = gowa::device_status(&data) else {
            return Ok(gowa::status_from_device_fields(list_state, fallback_jid));
        };
        if ds.is_logged_in && ds.is_connected {
            let mut st = state.lock().await;
            st.reconnect_attempts = 0;
            st.last_reconnect = None;
            return Ok(Status { link: Link::Connected, me: ds.jid.or(fallback_jid) });
        }
        if ds.is_logged_in && !ds.is_connected {
            let should_reconnect = {
                let st = state.lock().await;
                st.reconnect_attempts < MAX_RECONNECT_ATTEMPTS
                    && st.last_reconnect.is_none_or(|t| t.elapsed() >= RECONNECT_COOLDOWN)
            };
            if should_reconnect {
                let rpath = format!("/devices/{}/reconnect", path_component(id));
                let rres = http.call(Method::POST, &rpath, &[], None, Duration::from_secs(10)).await;
                let mut st = state.lock().await;
                st.last_reconnect = Some(Instant::now());
                st.reconnect_attempts = st.reconnect_attempts.saturating_add(1);
                drop(st);
                if let Ok((_, rcode)) = rres {
                    if (200..300).contains(&rcode) {
                        return Ok(Status { link: Link::Reconnecting, me: ds.jid.or(fallback_jid) });
                    }
                }
            }
            return Ok(Status { link: Link::Disconnected, me: ds.jid.or(fallback_jid) });
        }
        {
            let mut st = state.lock().await;
            st.reconnect_attempts = 0;
            st.last_reconnect = None;
        }
        Ok(gowa::status_from_device_status(&ds, list_state))
    }

    async fn gowa_reconcile_existing(
        http: &Http,
        state: &tokio::sync::Mutex<GowaState>,
    ) -> Result<(String, Status), WaError> {
        let list = Self::gowa_list_devices(http).await?;
        let preferred = state.lock().await.id.clone();
        if let Some(dev) = gowa::select_device(&list, preferred.as_deref()) {
            let id = dev.id.clone();
            let list_state = dev.state.clone();
            let fallback_jid = dev.jid.clone();
            state.lock().await.id = Some(id.clone());
            let status = Self::gowa_verify_status(http, state, &id, Some(&list_state), fallback_jid).await?;
            return Ok((id, status));
        }
        // Fallback probe directly for `"coucou"` in case list pagination omitted it briefly.
        let (sdata, scode) = http.get("/devices/coucou/status", &[]).await?;
        if (200..300).contains(&scode) {
            state.lock().await.id = Some("coucou".into());
            let status = if let Some(ds) = gowa::device_status(&sdata) {
                gowa::status_from_device_status(&ds, None)
            } else {
                Status { link: Link::NeedsQr, me: None }
            };
            return Ok(("coucou".into(), status));
        }
        Err(WaError::DeviceExists)
    }

    async fn gowa_device(
        http: &Http,
        state: &tokio::sync::Mutex<GowaState>,
        init_lock: &tokio::sync::Mutex<()>,
    ) -> Result<(String, Status), WaError> {
        let _guard = init_lock.lock().await;
        let list = Self::gowa_list_devices(http).await?;
        let preferred = state.lock().await.id.clone();
        if let Some(dev) = gowa::select_device(&list, preferred.as_deref()) {
            let id = dev.id.clone();
            let list_state = dev.state.clone();
            let fallback_jid = dev.jid.clone();
            state.lock().await.id = Some(id.clone());
            let status = Self::gowa_verify_status(http, state, &id, Some(&list_state), fallback_jid).await?;
            return Ok((id, status));
        }
        let create = http
            .call(Method::POST, "/devices", &[], Some(json!({"device_id": "coucou"})), Duration::from_secs(10))
            .await?;
        match Self::gowa_check(&create.0, create.1) {
            Ok(()) => {
                state.lock().await.id = Some("coucou".into());
                let status = Self::gowa_verify_status(http, state, "coucou", None, None)
                    .await
                    .unwrap_or(Status { link: Link::NeedsQr, me: None });
                Ok(("coucou".into(), status))
            }
            Err(WaError::DeviceExists) => Self::gowa_reconcile_existing(http, state).await,
            Err(e) => Err(e),
        }
    }

    async fn gowa_id(
        http: &Http,
        state: &tokio::sync::Mutex<GowaState>,
        init_lock: &tokio::sync::Mutex<()>,
    ) -> Result<String, WaError> {
        if let Some(id) = state.lock().await.id.clone() {
            return Ok(id);
        }
        Ok(Self::gowa_device(http, state, init_lock).await?.0)
    }

    async fn gowa_scoped(
        http: &Http,
        state: &tokio::sync::Mutex<GowaState>,
        init_lock: &tokio::sync::Mutex<()>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Vec<u8>, WaError> {
        let id = Self::gowa_id(http, state, init_lock).await?;
        let mut q: Vec<(&str, String)> = query.to_vec();
        q.push(("device_id", id.clone()));
        let headers = [("X-Device-Id", id.as_str())];
        let (data, code) = http.call_with_headers(method, path, &q, &headers, body, Duration::from_secs(10)).await?;
        if gowa::error_code(&data).as_deref() == Some("DEVICE_NOT_FOUND") {
            let mut st = state.lock().await;
            if st.id.as_deref() == Some(id.as_str()) {
                st.id = None;
            }
        }
        Self::gowa_check(&data, code)?;
        Ok(data)
    }

    // ── OpenWA ──

    fn openwa_check(data: &[u8], code: u16) -> Result<(), WaError> {
        if code == 401 || code == 403 {
            return Err(WaError::Unauthorized);
        }
        if !(200..300).contains(&code) {
            return Err(WaError::Refused(openwa::error_message(data).unwrap_or_else(|| format!("HTTP {code}"))));
        }
        Ok(())
    }

    async fn openwa_start(http: &Http, id: &str, fallback: openwa::Session) -> Result<openwa::Session, WaError> {
        let (started, code) = http.call(Method::POST, &format!("/api/sessions/{}/start", path_component(id)), &[], None, Duration::from_secs(10)).await?;
        Self::openwa_check(&started, code)?;
        Ok(serde_json::from_slice::<Value>(&started).ok().as_ref().and_then(openwa::session).unwrap_or(fallback))
    }

    async fn openwa_session(http: &Http, slot: &tokio::sync::Mutex<Option<String>>) -> Result<openwa::Session, WaError> {
        let (data, code) = http.get("/api/sessions", &[]).await?;
        Self::openwa_check(&data, code)?;
        let all = openwa::sessions(&data);
        let known = slot.lock().await.clone();
        let pick = all
            .iter()
            .find(|s| s.status == "ready")
            .or_else(|| all.iter().find(|s| Some(&s.id) == known.as_ref()))
            .or_else(|| all.iter().find(|s| s.name == "coucou"))
            .or(all.first())
            .cloned();
        if let Some(s) = pick {
            *slot.lock().await = Some(s.id.clone());
            if openwa::needs_start(&s.status) {
                return Self::openwa_start(http, &s.id.clone(), s).await;
            }
            return Ok(s);
        }
        let (made, made_code) = http.call(Method::POST, "/api/sessions", &[], Some(json!({"name": "coucou"})), Duration::from_secs(10)).await?;
        Self::openwa_check(&made, made_code)?;
        let s = serde_json::from_slice::<Value>(&made)
            .ok()
            .as_ref()
            .and_then(openwa::session)
            .ok_or_else(|| WaError::Refused("session".into()))?;
        *slot.lock().await = Some(s.id.clone());
        Self::openwa_start(http, &s.id.clone(), s).await
    }

    async fn openwa_id(http: &Http, slot: &tokio::sync::Mutex<Option<String>>) -> Result<String, WaError> {
        if let Some(id) = slot.lock().await.clone() {
            return Ok(id);
        }
        Ok(Self::openwa_session(http, slot).await?.id)
    }

    async fn openwa_scoped(http: &Http, slot: &tokio::sync::Mutex<Option<String>>, method: Method, path: &str, query: &[(&str, String)], body: Option<Value>) -> Result<Vec<u8>, WaError> {
        let id = Self::openwa_id(http, slot).await?;
        let (data, code) = http.call(method, &format!("/api/sessions/{}{path}", path_component(&id)), query, body, Duration::from_secs(10)).await?;
        Self::openwa_check(&data, code)?;
        Ok(data)
    }

    // ── The face ──

    /// The link to WhatsApp (sets up the gateway's device or session the first time).
    pub async fn status(&self) -> Result<Status, WaError> {
        match self {
            Provider::Gowa { http, device, init_lock } => Ok(Self::gowa_device(http, device, init_lock).await?.1),
            Provider::Openwa { http, session } => Ok(openwa::status(&Self::openwa_session(http, session).await?)),
        }
    }

    /// The QR to scan; None when there is none to show (already linked, not ready yet).
    pub async fn qr(&self) -> Result<Option<Qr>, WaError> {
        match self {
            Provider::Gowa { http, device, init_lock } => {
                let id = Self::gowa_id(http, device, init_lock).await?;
                // GOWA answers once WhatsApp has handed it the first code: a few seconds.
                let (data, code) = http.call(Method::GET, &format!("/devices/{}/login", path_component(&id)), &[], None, Duration::from_secs(45)).await?;
                if gowa::error_code(&data).as_deref() == Some("ALREADY_LOGGED_IN") {
                    return Ok(None);
                }
                Self::gowa_check(&data, code)?;
                let Some((path, seconds)) = gowa::qr_path(&data) else { return Ok(None) };
                // The PNG is served by the gateway itself: fetched from the configured URL,
                // whatever host the link names.
                let (png, png_code) = http.get(&path, &[]).await?;
                if png_code != 200 || !png.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
                    return Ok(None);
                }
                // qr_duration is half the code's life: asking again sooner restarts the pairing.
                Ok(Some(Qr { data_url: gateway::png_data_url(&png), seconds: (seconds * 2).saturating_sub(5).max(20) }))
            }
            Provider::Openwa { http, session } => {
                let id = Self::openwa_id(http, session).await?;
                let (data, code) = http.get(&format!("/api/sessions/{}/qr", path_component(&id)), &[]).await?;
                if code == 400 {
                    return Ok(None); // not started, already linked, or not ready yet
                }
                Self::openwa_check(&data, code)?;
                Ok(openwa::qr_data_url(&data).map(|data_url| Qr { data_url, seconds: 15 }))
            }
        }
    }

    /// Tells the gateway to post new messages to Coucou's local webhook, signed with `secret`.
    pub async fn register_webhook(&self, url: &str, secret: &str) -> Result<(), WaError> {
        match self {
            Provider::Gowa { http, device, init_lock } => {
                let id = Self::gowa_id(http, device, init_lock).await?;
                let body = json!({"webhook_url": url, "webhook_secret": secret, "webhook_events": "message"});
                let (data, code) = http.call(Method::PATCH, &format!("/devices/{}/webhook", path_component(&id)), &[], Some(body), Duration::from_secs(10)).await?;
                Self::gowa_check(&data, code)
            }
            Provider::Openwa { http, session } => {
                let id = path_component(&Self::openwa_id(http, session).await?);
                let body = json!({"url": url, "events": ["message.received", "message.sent"], "secret": secret});
                let (list, list_code) = http.get(&format!("/api/sessions/{id}/webhooks"), &[]).await?;
                Self::openwa_check(&list, list_code)?;
                let hooks: Vec<Value> = serde_json::from_slice(&list).unwrap_or_default();
                let mine = hooks.iter().find(|h| h.get("url").and_then(Value::as_str) == Some(url)).and_then(|h| h.get("id")).and_then(Value::as_str);
                let (data, code) = match mine {
                    Some(hook) => http.call(Method::PUT, &format!("/api/sessions/{id}/webhooks/{}", path_component(hook)), &[], Some(body), Duration::from_secs(10)).await?,
                    None => http.call(Method::POST, &format!("/api/sessions/{id}/webhooks"), &[], Some(body), Duration::from_secs(10)).await?,
                };
                Self::openwa_check(&data, code)
            }
        }
    }

    /// Messages of every chat since `since_ms` (the polling fallback), oldest first.
    pub async fn recent_messages(&self, since_ms: i64, me: Option<&str>) -> Result<Vec<Message>, WaError> {
        let mut out = match self {
            Provider::Gowa { http, device, init_lock } => {
                let chats = gowa::chats(&Self::gowa_scoped(http, device, init_lock, Method::GET, "/chats", &[("limit", "20".into())], None).await?);
                let mut out = Vec::new();
                // Only the chats that moved since then (newest first from the gateway).
                for (jid, name, _) in chats.into_iter().take(8).filter(|c| c.2 > since_ms) {
                    let path = format!("/chat/{}/messages", path_component(&jid));
                    let data = Self::gowa_scoped(http, device, init_lock, Method::GET, &path, &[("limit", "10".into()), ("start_time", gateway::iso_utc(since_ms))], None).await?;
                    out.extend(gowa::messages(&data, me).into_iter().map(|mut m| {
                        if m.chat_name.is_none() && !name.is_empty() && model::is_group(&jid) {
                            m.chat_name = Some(name.clone());
                        }
                        m
                    }));
                }
                out
            }
            Provider::Openwa { http, session } => {
                let q = [("since", since_ms.to_string()), ("limit", "50".into()), ("inlineMedia", "false".into())];
                openwa::messages(&Self::openwa_scoped(http, session, Method::GET, "/messages", &q, None).await?, me)
            }
        };
        out.sort_by_key(|m| m.date);
        Ok(out)
    }

    /// The latest `limit` messages of one chat, oldest first.
    pub async fn messages(&self, chat: &str, limit: usize, me: Option<&str>) -> Result<Vec<Message>, WaError> {
        let mut out = match self {
            Provider::Gowa { http, device, init_lock } => {
                let path = format!("/chat/{}/messages", path_component(chat));
                gowa::messages(&Self::gowa_scoped(http, device, init_lock, Method::GET, &path, &[("limit", limit.to_string())], None).await?, me)
            }
            Provider::Openwa { http, session } => {
                let q = [("chatId", openwa::chat_id(chat)), ("limit", limit.to_string()), ("inlineMedia", "false".into())];
                openwa::messages(&Self::openwa_scoped(http, session, Method::GET, "/messages", &q, None).await?, me)
            }
        };
        out.sort_by_key(|m| m.date);
        Ok(out)
    }

    /// Sends a text to an existing chat; the new message's id when the gateway gives it.
    pub async fn send(&self, text: &str, chat: &str) -> Result<Option<String>, WaError> {
        match self {
            Provider::Gowa { http, device, init_lock } => {
                let data = Self::gowa_scoped(http, device, init_lock, Method::POST, "/send/message", &[], Some(json!({"phone": chat, "message": text}))).await?;
                Ok(gowa::sent_id(&data))
            }
            Provider::Openwa { http, session } => {
                let data = Self::openwa_scoped(http, session, Method::POST, "/messages/send-text", &[], Some(json!({"chatId": openwa::chat_id(chat), "text": text}))).await?;
                Ok(serde_json::from_slice::<Value>(&data).ok().and_then(|v| v.get("messageId").and_then(Value::as_str).map(str::to_string)))
            }
        }
    }

    /// Marks the chat read up to `last_incoming` (the newest message received in it).
    pub async fn mark_read(&self, chat: &str, last_incoming: Option<&str>) -> Result<(), WaError> {
        match self {
            Provider::Gowa { http, device, init_lock } => {
                let Some(id) = last_incoming else { return Ok(()) };
                let path = format!("/message/{}/read", path_component(id));
                Self::gowa_scoped(http, device, init_lock, Method::POST, &path, &[], Some(json!({"phone": chat}))).await.map(|_| ())
            }
            Provider::Openwa { http, session } => {
                Self::openwa_scoped(http, session, Method::POST, "/chats/read", &[], Some(json!({"chatId": openwa::chat_id(chat)}))).await.map(|_| ())
            }
        }
    }

    /// A group's name, when the messages don't carry it.
    pub async fn group_name(&self, chat: &str) -> Option<String> {
        if !model::is_group(chat) {
            return None;
        }
        match self {
            Provider::Gowa { http, device, init_lock } => {
                let data = Self::gowa_scoped(http, device, init_lock, Method::GET, "/group/info", &[("group_id", chat.to_string())], None).await.ok()?;
                gowa::group_name(&data)
            }
            Provider::Openwa { http, session } => {
                let data = Self::openwa_scoped(http, session, Method::GET, &format!("/groups/{}", path_component(chat)), &[], None).await.ok()?;
                let v: Value = serde_json::from_slice(&data).ok()?;
                v.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_stay_on_the_gateway() {
        assert_eq!(path_component("1203@g.us"), "1203@g.us");
        assert_eq!(path_component("a/b?c#d e"), "a%2Fb%3Fc%23d%20e");
        assert_eq!(path_component("../x"), "..%2Fx");
        let base = parse_base("http://127.0.0.1:3000").unwrap();
        assert_eq!(endpoint(&base, "/devices", &[]).unwrap().as_str(), "http://127.0.0.1:3000/devices");
        let q = endpoint(&base, "/chats", &[("limit", "20".into()), ("device_id", "a&b=c".into())]).unwrap();
        assert_eq!(q.as_str(), "http://127.0.0.1:3000/chats?limit=20&device_id=a%26b%3Dc");
        let prefixed = parse_base("http://127.0.0.1:3000/gowa/").unwrap();
        assert_eq!(endpoint(&prefixed, "/devices", &[]).unwrap().as_str(), "http://127.0.0.1:3000/gowa/devices");
        assert!(parse_base("ftp://127.0.0.1").is_none());
        assert!(parse_base("http://user:pass@127.0.0.1:3000").is_none());
        assert!(parse_base("not a url").is_none());
        assert_eq!(basic_auth("user:pass"), "Basic dXNlcjpwYXNz");
    }

    #[test]
    fn credentials_go_where_each_gateway_wants_them() {
        let base = parse_base("http://127.0.0.1:3000").unwrap();
        let Provider::Gowa { http, .. } = Provider::new(Kind::Gowa, base.clone(), Some("admin:secret".into())).unwrap() else { panic!() };
        assert_eq!(http.headers, vec![("Authorization", "Basic YWRtaW46c2VjcmV0".to_string())]);
        // A GOWA credential without "user:" is not basic auth: nothing is sent.
        let Provider::Gowa { http, .. } = Provider::new(Kind::Gowa, base.clone(), Some("justakey".into())).unwrap() else { panic!() };
        assert!(http.headers.is_empty());
        let Provider::Openwa { http, .. } = Provider::new(Kind::Openwa, base, Some("k-123".into())).unwrap() else { panic!() };
        assert_eq!(http.headers, vec![("X-API-Key", "k-123".to_string())]);
    }

    #[test]
    fn errors_are_read_like_the_mac() {
        assert_eq!(Provider::gowa_check(br#"{"code":"x"}"#, 401), Err(WaError::Unauthorized));
        assert_eq!(Provider::gowa_check(br#"{"code":"AUTHENTICATION_ERROR"}"#, 401), Err(WaError::NotLoggedIn));
        assert_eq!(Provider::gowa_check(br#"{"code":"INVALID_JID"}"#, 400), Err(WaError::Refused("INVALID_JID".into())));
        assert_eq!(Provider::gowa_check(b"", 500), Err(WaError::Refused("HTTP 500".into())));
        assert_eq!(Provider::gowa_check(b"", 200), Ok(()));
        assert_eq!(Provider::openwa_check(b"", 403), Err(WaError::Unauthorized));
        assert_eq!(Provider::openwa_check(br#"{"message":"Session not found"}"#, 404), Err(WaError::Refused("Session not found".into())));
        assert_eq!(Provider::gowa_check(br#"{"code":"DEVICE_ALREADY_EXISTS"}"#, 409), Err(WaError::DeviceExists));
    }

    async fn mock_gowa<F>(handler: F) -> (Url, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = std::sync::Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first = req.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let target = parts.next().unwrap_or("");
                    let (code, body) = handler(method, target, &req);
                    let resp = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (parse_base(&format!("http://127.0.0.1:{port}")).unwrap(), task)
    }

    #[test]
    fn gowa_v10_reuses_existing_authenticated_device_without_creating_duplicate() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let posts_c = posts.clone();
            let (base, srv) = mock_gowa(move |m, target, _| {
                if m == "POST" && target == "/devices" {
                    posts_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return (409, r#"{"code":"DEVICE_ALREADY_EXISTS"}"#.into());
                }
                if m == "GET" && target.starts_with("/devices?") {
                    return (200, r#"{"code":"SUCCESS","results":{"data":[{"id":"coucou","state":"logged_in","jid":"628111@s.whatsapp.net"}],"pagination":{"limit":100,"offset":0,"total":1}}}"#.into());
                }
                if m == "GET" && target == "/devices/coucou/status" {
                    return (200, r#"{"code":"SUCCESS","results":{"device_id":"coucou","is_connected":true,"is_logged_in":true,"jid":"628111@s.whatsapp.net"}}"#.into());
                }
                (404, r#"{"code":"NOT_FOUND"}"#.into())
            }).await;
            let p = Provider::new(Kind::Gowa, base, None).unwrap();
            let st = p.status().await.unwrap();
            assert_eq!(st, Status { link: Link::Connected, me: Some("628111@s.whatsapp.net".into()) });
            assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 0);
            srv.abort();
        });
    }

    #[test]
    fn gowa_v10_reuses_unauthenticated_device_and_requests_qr_only() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let posts_c = posts.clone();
            let (base, srv) = mock_gowa(move |m, target, _| {
                if m == "POST" && target == "/devices" {
                    posts_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return (409, r#"{"code":"DEVICE_ALREADY_EXISTS"}"#.into());
                }
                if m == "GET" && target.starts_with("/devices?") {
                    return (200, r#"{"code":"SUCCESS","results":{"data":[{"id":"coucou","state":"disconnected"}],"pagination":{"limit":0,"offset":0,"total":1}}}"#.into());
                }
                if m == "GET" && target == "/devices/coucou/status" {
                    return (200, r#"{"code":"SUCCESS","results":{"device_id":"coucou","is_connected":false,"is_logged_in":false,"jid":""}}"#.into());
                }
                (404, r#"{"code":"NOT_FOUND"}"#.into())
            }).await;
            let p = Provider::new(Kind::Gowa, base, None).unwrap();
            let st = p.status().await.unwrap();
            assert_eq!(st, Status { link: Link::NeedsQr, me: None });
            assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 0);
            srv.abort();
        });
    }

    #[test]
    fn gowa_v10_reconnects_disconnected_logged_in_device_with_cooldown() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let reconnects = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let r_c = reconnects.clone();
            let (base, srv) = mock_gowa(move |m, target, _| {
                if m == "GET" && target.starts_with("/devices?") {
                    return (200, r#"{"code":"SUCCESS","results":{"data":[{"id":"coucou","state":"disconnected","jid":"628111@s.whatsapp.net"}],"pagination":{"limit":100,"offset":0,"total":1}}}"#.into());
                }
                if m == "GET" && target == "/devices/coucou/status" {
                    return (200, r#"{"code":"SUCCESS","results":{"device_id":"coucou","is_connected":false,"is_logged_in":true,"jid":"628111@s.whatsapp.net"}}"#.into());
                }
                if m == "POST" && target == "/devices/coucou/reconnect" {
                    r_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return (200, r#"{"code":"SUCCESS","results":{}}"#.into());
                }
                (404, r#"{"code":"NOT_FOUND"}"#.into())
            }).await;
            let p = Provider::new(Kind::Gowa, base, None).unwrap();
            assert_eq!(p.status().await.unwrap().link, Link::Reconnecting);
            assert_eq!(p.status().await.unwrap().link, Link::Disconnected, "cooldown prevents spamming reconnect");
            assert_eq!(reconnects.load(std::sync::atomic::Ordering::SeqCst), 1);
            srv.abort();
        });
    }

    #[test]
    fn gowa_concurrent_init_creates_once_and_reconciles_already_exists() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let created = std::sync::Arc::new(AtomicBool::new(false));
            let posts = std::sync::Arc::new(AtomicUsize::new(0));
            let (c1, p1) = (created.clone(), posts.clone());
            let (base, srv) = mock_gowa(move |m, target, _| {
                if m == "GET" && target.starts_with("/devices?") {
                    if c1.load(Ordering::SeqCst) {
                        return (200, r#"{"code":"SUCCESS","results":{"data":[{"id":"coucou","state":"disconnected"}],"pagination":{"limit":100,"offset":0,"total":1}}}"#.into());
                    }
                    return (200, r#"{"code":"SUCCESS","results":{"data":[],"pagination":{"limit":100,"offset":0,"total":0}}}"#.into());
                }
                if m == "POST" && target == "/devices" {
                    p1.fetch_add(1, Ordering::SeqCst);
                    c1.store(true, Ordering::SeqCst);
                    // Simulate race where another client already registered `"coucou"`.
                    return (409, r#"{"code":"DEVICE_ALREADY_EXISTS","message":"device coucou already exists"}"#.into());
                }
                if m == "GET" && target == "/devices/coucou/status" {
                    return (200, r#"{"code":"SUCCESS","results":{"device_id":"coucou","is_connected":false,"is_logged_in":false,"jid":""}}"#.into());
                }
                (404, r#"{"code":"NOT_FOUND"}"#.into())
            }).await;
            let p = std::sync::Arc::new(Provider::new(Kind::Gowa, base, None).unwrap());
            let futs: Vec<_> = (0..5).map(|_| {
                let p = p.clone();
                tokio::spawn(async move { p.status().await.unwrap() })
            }).collect();
            for f in futs {
                assert_eq!(f.await.unwrap().link, Link::NeedsQr);
            }
            assert_eq!(posts.load(Ordering::SeqCst), 1, "init_lock serializes creation across concurrent callers");
            srv.abort();
        });
    }

    #[test]
    fn gowa_unresolvable_conflict_and_schema_mismatch_never_create_or_fake_connected() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // 1) Incompatible /devices schema -> IncompatibleApi, ZERO POST /devices.
            let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let p_c = posts.clone();
            let (base, srv) = mock_gowa(move |m, _, _| {
                if m == "POST" {
                    p_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                (200, r#"{"code":"SUCCESS","results":{"unknown_shape":1}}"#.into())
            }).await;
            let p = Provider::new(Kind::Gowa, base, None).unwrap();
            assert_eq!(p.status().await, Err(WaError::IncompatibleApi("GET /devices".into())));
            assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 0);
            srv.abort();

            // 2) Unresolvable DEVICE_ALREADY_EXISTS -> WaError::DeviceExists.
            let (base2, srv2) = mock_gowa(move |m, target, _| {
                if m == "GET" && target.starts_with("/devices?") {
                    return (200, r#"{"code":"SUCCESS","results":{"data":[],"pagination":{"limit":100,"offset":0,"total":0}}}"#.into());
                }
                if m == "POST" && target == "/devices" {
                    return (409, r#"{"code":"DEVICE_ALREADY_EXISTS"}"#.into());
                }
                (404, r#"{"code":"NOT_FOUND"}"#.into())
            }).await;
            let p2 = Provider::new(Kind::Gowa, base2, None).unwrap();
            assert_eq!(p2.status().await, Err(WaError::DeviceExists));
            srv2.abort();
        });
    }

    #[test]
    fn gowa_v9_bare_array_fallback_and_x_device_id_and_stale_cache_reset() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let saw_header = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s_c = saw_header.clone();
            let (base, srv) = mock_gowa(move |m, target, req| {
                if m == "GET" && target.starts_with("/devices?") {
                    return (200, r#"{"code":"SUCCESS","results":[{"id":"old-id","state":"logged_in","jid":"628111@s.whatsapp.net"}]}"#.into());
                }
                if m == "GET" && target == "/devices/old-id/status" {
                    return (404, r#"{"code":"NOT_FOUND"}"#.into());
                }
                if m == "GET" && target.starts_with("/chats?") {
                    if req.to_ascii_lowercase().contains("x-device-id: old-id") {
                        s_c.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    return (404, r#"{"code":"DEVICE_NOT_FOUND"}"#.into());
                }
                (404, r#"{"code":"NOT_FOUND"}"#.into())
            }).await;
            let p = Provider::new(Kind::Gowa, base, None).unwrap();
            assert_eq!(p.status().await.unwrap().link, Link::Connected);
            assert!(p.recent_messages(0, None).await.is_err());
            assert!(saw_header.load(std::sync::atomic::Ordering::SeqCst), "X-Device-Id header sent on scoped calls");
            let Provider::Gowa { device, .. } = &p else { panic!() };
            assert_eq!(device.lock().await.id, None, "DEVICE_NOT_FOUND clears stale cached device id");
            srv.abort();
        });
    }
}
