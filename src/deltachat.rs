//! Delta Chat channel backed by `deltachat-rpc-server`.
//!
//! Trust rests on OpenPGP keys, not on mail headers. Delta Chat binds every
//! key-contact to the key that signed its messages, so a message is accepted
//! only when it was end-to-end encrypted, arrived in a one-to-one chat, and its
//! sender's key fingerprint is in `deltachat.allowed_fingerprints`. Contacts
//! known only by address (plain email) carry no key and are always refused.

mod rpc;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::channel::{InboundImage, InboundVoice, RawMessage};
use crate::config::Config;
use crate::image::DownloadedImage;
use crate::voice::AudioClip;

pub(crate) use rpc::Rpc;

pub const CHANNEL_ID: &str = "deltachat";
pub const DEFAULT_RPC_SERVER: &str = "deltachat-rpc-server";
pub const DEFAULT_DISPLAY_NAME: &str = "Push";
/// Delta Chat ids at or below this value are special (self, device, info).
const LAST_SPECIAL_ID: u64 = 9;
/// How long a poll waits for a new-message event before checking again.
const FRESH_WAIT: Duration = Duration::from_secs(30);
const PAIR_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// `[deltachat]` settings.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeltaChatConfig {
    /// Path or name of the `deltachat-rpc-server` binary.
    #[serde(default = "default_rpc_server")]
    pub rpc_server: String,
    /// Environment variable holding a `DCACCOUNT:` or `DCLOGIN:` code.
    #[serde(default)]
    pub account_qr_env: Option<String>,
    /// Mail address for a normal mail account.
    #[serde(default)]
    pub addr: Option<String>,
    /// Environment variable holding the mail account password.
    #[serde(default)]
    pub password_env: Option<String>,
    #[serde(default = "default_display_name")]
    pub display_name: String,
    /// OpenPGP fingerprints of contacts allowed to talk to Push.
    #[serde(default)]
    pub allowed_fingerprints: Vec<String>,
    /// Account data directory. Defaults to `<PUSH_HOME>/deltachat`.
    #[serde(default)]
    pub data_dir: Option<String>,
}

fn default_rpc_server() -> String {
    DEFAULT_RPC_SERVER.to_string()
}

fn default_display_name() -> String {
    DEFAULT_DISPLAY_NAME.to_string()
}

impl DeltaChatConfig {
    /// Checks the section independently of whether the channel is enabled.
    pub(crate) fn validate(&self) -> Result<()> {
        if self.rpc_server.trim().is_empty() {
            bail!("deltachat.rpc_server cannot be empty");
        }
        if self.display_name.trim().is_empty() || self.display_name.contains('\n') {
            bail!("deltachat.display_name must be one non-empty line");
        }
        for (key, value) in [
            ("account_qr_env", &self.account_qr_env),
            ("password_env", &self.password_env),
            ("addr", &self.addr),
            ("data_dir", &self.data_dir),
        ] {
            if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                bail!("deltachat.{key} cannot be empty");
            }
        }
        if self.account_qr_env.is_some() && (self.addr.is_some() || self.password_env.is_some()) {
            bail!(
                "set either deltachat.account_qr_env or deltachat.addr with password_env, not both"
            );
        }
        if self.addr.is_some() != self.password_env.is_some() {
            bail!("deltachat.addr and deltachat.password_env must be set together");
        }
        if self.addr.as_deref().is_some_and(|addr| !addr.contains('@')) {
            bail!("deltachat.addr must be a mail address");
        }
        for fingerprint in &self.allowed_fingerprints {
            normalize_fingerprint(fingerprint).with_context(|| {
                format!("invalid deltachat.allowed_fingerprints entry {fingerprint:?}")
            })?;
        }
        Ok(())
    }

    /// Checks what the gateway needs to run the channel.
    pub(crate) fn validate_enabled(&self) -> Result<()> {
        if self.allowed_fingerprints.is_empty() {
            bail!(
                "set deltachat.allowed_fingerprints for Delta Chat; run `push deltachat pair` to get a fingerprint"
            );
        }
        Ok(())
    }

    pub(crate) fn allowed_set(&self) -> HashSet<String> {
        self.allowed_fingerprints
            .iter()
            .filter_map(|value| normalize_fingerprint(value).ok())
            .collect()
    }
}

/// Upper-case hex without spaces. Accepts v4 (40) and v6 (64) fingerprints.
pub(crate) fn normalize_fingerprint(value: &str) -> Result<String> {
    let hex: String = value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if !matches!(hex.len(), 40 | 64) || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("expected a 40 or 64 digit hex OpenPGP fingerprint");
    }
    Ok(hex)
}

/// Groups of four, as Delta Chat shows them.
pub(crate) fn format_fingerprint(hex: &str) -> String {
    hex.as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Computes the OpenPGP fingerprint of the key in a Delta Chat vCard.
///
/// Returns `None` when the vCard has no key (an address-contact) or the key
/// cannot be parsed.
pub(crate) fn fingerprint_from_vcard(vcard: &str) -> Option<String> {
    let key = vcard.lines().find_map(|line| {
        let value = line.trim_end_matches('\r').strip_prefix("KEY:")?;
        value
            .strip_prefix("data:application/pgp-keys;base64\\,")
            .or_else(|| value.strip_prefix("data:application/pgp-keys;base64,"))
    })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .ok()?;
    primary_key_fingerprint(&bytes)
}

/// Fingerprint of the first (primary) public-key packet, per RFC 9580.
pub(crate) fn primary_key_fingerprint(data: &[u8]) -> Option<String> {
    let first = *data.first()?;
    if first & 0x80 == 0 {
        return None;
    }
    let (tag, len, header): (u8, usize, usize) = if first & 0x40 != 0 {
        let tag = first & 0x3f;
        let o1 = *data.get(1)? as usize;
        match o1 {
            0..=191 => (tag, o1, 2),
            192..=223 => {
                let o2 = *data.get(2)? as usize;
                (tag, ((o1 - 192) << 8) + o2 + 192, 3)
            }
            255 => {
                let b = data.get(2..6)?;
                (
                    tag,
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize,
                    6,
                )
            }
            _ => return None,
        }
    } else {
        let tag = (first >> 2) & 0x0f;
        match first & 0x03 {
            0 => (tag, *data.get(1)? as usize, 2),
            1 => {
                let b = data.get(1..3)?;
                (tag, u16::from_be_bytes([b[0], b[1]]) as usize, 3)
            }
            2 => {
                let b = data.get(1..5)?;
                (
                    tag,
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize,
                    5,
                )
            }
            _ => return None,
        }
    };
    if tag != 6 {
        return None;
    }
    let body = data.get(header..header.checked_add(len)?)?;
    match body.first()? {
        4 => {
            let len = u16::try_from(body.len()).ok()?;
            let mut hasher = Sha1::new();
            hasher.update([0x99]);
            hasher.update(len.to_be_bytes());
            hasher.update(body);
            Some(hex_upper(&hasher.finalize()))
        }
        6 => {
            let len = u32::try_from(body.len()).ok()?;
            let mut hasher = Sha256::new();
            hasher.update([0x9b]);
            hasher.update(len.to_be_bytes());
            hasher.update(body);
            Some(hex_upper(&hasher.finalize()))
        }
        _ => None,
    }
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// Where the account data lives.
pub(crate) fn data_dir(cfg: &Config, dc: &DeltaChatConfig) -> PathBuf {
    match &dc.data_dir {
        Some(dir) => PathBuf::from(crate::util::expand_home(dir)),
        None => cfg.paths.root.join("deltachat"),
    }
}

/// The facts the trust decision needs about one incoming message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inspected {
    pub msg_id: u64,
    pub chat_id: u64,
    pub sender_id: u64,
    pub is_single_chat: bool,
    pub encrypted: bool,
    pub fingerprint: Option<String>,
    pub text: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Image {
        path: String,
        mime: Option<String>,
        bytes: Option<usize>,
    },
    Voice {
        path: String,
        mime: String,
        name: String,
        bytes: Option<usize>,
    },
    /// System, info, sticker, file or other messages Push does not handle.
    Unsupported,
}

impl Inspected {
    pub(crate) fn from_message(message: &Value) -> Result<Self> {
        let id = |key: &str| {
            message
                .get(key)
                .and_then(Value::as_u64)
                .with_context(|| format!("Delta Chat message without {key}"))
        };
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let file = message
            .get("file")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mime = message
            .get("fileMime")
            .and_then(Value::as_str)
            .map(str::to_string);
        let bytes = message
            .get("fileBytes")
            .and_then(Value::as_u64)
            .and_then(|b| usize::try_from(b).ok());
        let name = message
            .get("fileName")
            .and_then(Value::as_str)
            .unwrap_or("voice")
            .to_string();
        let is_info = message
            .get("isInfo")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let view = message
            .get("viewType")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let sender_id = id("fromId")?;
        let kind = if is_info || sender_id <= LAST_SPECIAL_ID {
            Kind::Unsupported
        } else {
            match (view, file) {
                ("Text", _) => Kind::Text,
                ("Image" | "Gif", Some(path)) => Kind::Image { path, mime, bytes },
                ("Voice" | "Audio", Some(path)) => Kind::Voice {
                    path,
                    mime: mime.unwrap_or_else(|| "audio/ogg".to_string()),
                    name,
                    bytes,
                },
                _ => Kind::Unsupported,
            }
        };
        Ok(Self {
            msg_id: id("id")?,
            chat_id: id("chatId")?,
            sender_id,
            is_single_chat: false,
            encrypted: false,
            fingerprint: None,
            text,
            kind,
        })
    }

    /// Why this message must be refused, or `None` when it may be accepted.
    pub(crate) fn refusal(&self, allowed: &HashSet<String>) -> Option<&'static str> {
        if !self.is_single_chat {
            Some("group_chat")
        } else if !self.encrypted {
            Some("not_encrypted")
        } else if self.fingerprint.is_none() {
            Some("no_key")
        } else if !self
            .fingerprint
            .as_ref()
            .is_some_and(|fp| allowed.contains(fp))
        {
            Some("fingerprint_not_allowed")
        } else {
            None
        }
    }

    pub(crate) fn to_raw(&self, allowed: &HashSet<String>) -> RawMessage {
        let refusal = self.refusal(allowed);
        let mut images = Vec::new();
        let mut voice = None;
        match &self.kind {
            Kind::Image { path, mime, bytes } => images.push(InboundImage {
                locator: path.clone(),
                file_size: *bytes,
                mime_type: mime.clone(),
                data: None,
            }),
            Kind::Voice {
                path,
                mime,
                name,
                bytes,
            } => {
                voice = Some(InboundVoice {
                    locator: path.clone(),
                    file_size: *bytes,
                    mime_type: mime.clone(),
                    filename: name.clone(),
                    data: None,
                })
            }
            Kind::Text | Kind::Unsupported => {}
        }
        RawMessage {
            row_id: self.msg_id as i64,
            provider_event_id: None,
            channel: CHANNEL_ID,
            // The handle is the key fingerprint, never the forgeable address.
            handle: self.fingerprint.clone().unwrap_or_default(),
            chat_identifier: self.chat_id.to_string(),
            is_group: !self.is_single_chat,
            text: self.text.clone(),
            voice,
            images,
            is_from_me: false,
            is_supported: self.kind != Kind::Unsupported && refusal.is_none(),
            thread_id: None,
        }
    }
}

/// Per-message refusal, kept so `reject_reason` can report it precisely.
fn refusal_of(message: &RawMessage, allowed: &HashSet<String>) -> Option<&'static str> {
    if message.is_group {
        Some("group_chat")
    } else if message.handle.is_empty() {
        Some("not_encrypted_or_no_key")
    } else if !allowed.contains(&message.handle) {
        Some("fingerprint_not_allowed")
    } else if !message.is_supported {
        Some("unsupported_update")
    } else {
        None
    }
}

struct Session {
    rpc: Arc<Rpc>,
    account: u64,
    events: JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.events.abort();
    }
}

struct Inner {
    settings: DeltaChatConfig,
    dir: PathBuf,
    allowed: HashSet<String>,
    session: AsyncMutex<Option<Session>>,
    notify: Arc<Notify>,
    /// Chats verified as one-to-one with an allowed key.
    trusted_chats: Mutex<HashSet<u64>>,
}

#[derive(Clone)]
pub struct DeltaChat {
    inner: Arc<Inner>,
}

impl DeltaChat {
    pub fn new(cfg: &Config) -> Result<Self> {
        let settings = cfg
            .deltachat
            .clone()
            .context("Delta Chat is not configured; add a [deltachat] section")?;
        let dir = data_dir(cfg, &settings);
        Ok(Self {
            inner: Arc::new(Inner {
                allowed: settings.allowed_set(),
                settings,
                dir,
                session: AsyncMutex::new(None),
                notify: Arc::new(Notify::new()),
                trusted_chats: Mutex::default(),
            }),
        })
    }

    /// Returns a running server and the configured account, starting it if needed.
    async fn connect(&self) -> Result<(Arc<Rpc>, u64)> {
        let mut session = self.inner.session.lock().await;
        if let Some(existing) = session.as_ref() {
            if existing.rpc.is_alive() && !existing.events.is_finished() {
                return Ok((existing.rpc.clone(), existing.account));
            }
            warn!("Delta Chat RPC server stopped; restarting it");
            *session = None;
        }
        self.inner.settings.validate_enabled()?;
        let rpc = Rpc::spawn(&self.inner.settings.rpc_server, &self.inner.dir)?;
        let account = existing_account(&rpc)
            .await?
            .context("Delta Chat account is not set up; run `push deltachat setup` first")?;
        if !is_configured(&rpc, account).await? {
            bail!("Delta Chat account is not configured; run `push deltachat setup` first");
        }
        apply_bot_settings(&rpc, account, &self.inner.settings).await?;
        rpc.call("start_io", json!([account])).await?;
        let events = tokio::spawn(event_loop(rpc.clone(), self.inner.notify.clone()));
        info!("Delta Chat channel connected");
        *session = Some(Session {
            rpc: rpc.clone(),
            account,
            events,
        });
        Ok((rpc, account))
    }

    async fn fresh_ids(&self, rpc: &Rpc, account: u64) -> Result<Vec<u64>> {
        let value = rpc.call("get_fresh_msgs", json!([account])).await?;
        Ok(value
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default())
    }

    pub async fn poll(&self, since: i64) -> Result<Vec<RawMessage>> {
        loop {
            let (rpc, account) = self.connect().await?;
            let notified = self.inner.notify.notified();
            let since = u64::try_from(since).unwrap_or(0);
            let ids = self.fresh_ids(&rpc, account).await?;
            let (done, mut new): (Vec<u64>, Vec<u64>) =
                ids.into_iter().partition(|id| *id <= since);
            if !done.is_empty() {
                rpc.call("markseen_msgs", json!([account, done])).await?;
            }
            if !new.is_empty() {
                new.sort_unstable();
                let mut messages = Vec::with_capacity(new.len());
                for id in new {
                    let inspected = inspect(&rpc, account, id).await?;
                    let raw = inspected.to_raw(&self.inner.allowed);
                    if let Some(reason) = inspected.refusal(&self.inner.allowed) {
                        warn!(
                            msg_id = id,
                            reason,
                            fingerprint = inspected.fingerprint.as_deref().unwrap_or("-"),
                            "Delta Chat message refused"
                        );
                    } else {
                        self.inner
                            .trusted_chats
                            .lock()
                            .unwrap()
                            .insert(inspected.chat_id);
                    }
                    messages.push(raw);
                }
                return Ok(messages);
            }
            let _ = tokio::time::timeout(FRESH_WAIT, notified).await;
        }
    }

    pub async fn latest_cursor(&self) -> Result<i64> {
        let (rpc, account) = self.connect().await?;
        let max = self.fresh_ids(&rpc, account).await?.into_iter().max();
        Ok(max.map_or(0, |id| id as i64))
    }

    pub(crate) fn accept(&self, message: &RawMessage) -> Option<(String, String)> {
        if refusal_of(message, &self.inner.allowed).is_some() {
            return None;
        }
        Some((
            format!("deltachat:dm:{}", message.handle),
            message.chat_identifier.clone(),
        ))
    }

    pub(crate) fn reject_reason(&self, message: &RawMessage) -> &'static str {
        refusal_of(message, &self.inner.allowed).unwrap_or("unsupported_update")
    }

    /// Confirms that a reply target is a one-to-one chat with an allowed key.
    async fn trusted_chat(&self, rpc: &Rpc, account: u64, target: &str) -> Result<u64> {
        let chat: u64 = target
            .trim()
            .parse()
            .with_context(|| format!("invalid Delta Chat chat id {target:?}"))?;
        if self.inner.trusted_chats.lock().unwrap().contains(&chat) {
            return Ok(chat);
        }
        let fingerprint = chat_fingerprint(rpc, account, chat).await?;
        match fingerprint {
            Some(fp) if self.inner.allowed.contains(&fp) => {
                self.inner.trusted_chats.lock().unwrap().insert(chat);
                Ok(chat)
            }
            _ => bail!("Delta Chat chat {chat} is not a one-to-one chat with an allowed key"),
        }
    }

    pub async fn send_text(&self, target: &str, text: &str) -> Result<()> {
        let (rpc, account) = self.connect().await?;
        let chat = self.trusted_chat(&rpc, account, target).await?;
        rpc.call("misc_send_text_message", json!([account, chat, text]))
            .await?;
        Ok(())
    }

    pub async fn send_voice(&self, target: &str, clip: &AudioClip) -> Result<()> {
        let (rpc, account) = self.connect().await?;
        let chat = self.trusted_chat(&rpc, account, target).await?;
        let outbox = self.inner.dir.join("outbox");
        std::fs::create_dir_all(&outbox).context("create Delta Chat outbox")?;
        let path = outbox.join(format!(
            "{}-{}",
            uuid::Uuid::new_v4(),
            safe_name(&clip.filename)
        ));
        std::fs::write(&path, &clip.bytes).context("write Delta Chat voice file")?;
        let result = rpc
            .call(
                "send_msg",
                json!([account, chat, {
                    "file": path.to_string_lossy(),
                    "filename": clip.filename,
                    "viewtype": "Voice",
                }]),
            )
            .await;
        let _ = std::fs::remove_file(&path);
        result.map(|_| ())
    }

    pub async fn download_image(&self, image: &InboundImage) -> Result<DownloadedImage> {
        if let Some(bytes) = &image.data {
            return Ok(DownloadedImage {
                bytes: bytes.clone(),
            });
        }
        let bytes = read_blob(
            &self.inner.dir,
            &image.locator,
            crate::image::MAX_IMAGE_BYTES,
        )?;
        Ok(DownloadedImage { bytes })
    }

    pub async fn download_voice(&self, voice: &InboundVoice) -> Result<AudioClip> {
        let bytes = match &voice.data {
            Some(bytes) => bytes.clone(),
            None => read_blob(
                &self.inner.dir,
                &voice.locator,
                crate::voice::MAX_AUDIO_BYTES,
            )?,
        };
        Ok(AudioClip {
            bytes,
            filename: voice.filename.clone(),
            mime_type: voice.mime_type.clone(),
        })
    }
}

fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches('.').is_empty() {
        "voice.ogg".to_string()
    } else {
        cleaned
    }
}

/// Reads an attachment, refusing paths outside the Delta Chat data directory.
pub(crate) fn read_blob(dir: &Path, locator: &str, max: usize) -> Result<Vec<u8>> {
    let root = std::fs::canonicalize(dir).context("resolve Delta Chat directory")?;
    let path = std::fs::canonicalize(locator).context("resolve Delta Chat attachment")?;
    if !path.starts_with(&root) {
        bail!("Delta Chat attachment is outside the account directory");
    }
    let size = std::fs::metadata(&path)?.len();
    if size > max as u64 {
        bail!("Delta Chat attachment is larger than {max} bytes");
    }
    std::fs::read(&path).context("read Delta Chat attachment")
}

async fn existing_account(rpc: &Rpc) -> Result<Option<u64>> {
    let ids = rpc.call("get_all_account_ids", json!([])).await?;
    Ok(ids
        .as_array()
        .and_then(|ids| ids.iter().find_map(Value::as_u64)))
}

async fn apply_bot_settings(rpc: &Rpc, account: u64, settings: &DeltaChatConfig) -> Result<()> {
    rpc.call(
        "batch_set_config",
        json!([account, {
            "bot": "1",
            "displayname": settings.display_name,
            "mdns_enabled": "0",
        }]),
    )
    .await?;
    Ok(())
}

async fn contact_fingerprint(rpc: &Rpc, account: u64, contact: u64) -> Result<Option<String>> {
    if contact <= LAST_SPECIAL_ID {
        return Ok(None);
    }
    let vcard = rpc.call("make_vcard", json!([account, [contact]])).await?;
    Ok(vcard.as_str().and_then(fingerprint_from_vcard))
}

/// Fingerprint of the single other member of a one-to-one chat.
async fn chat_fingerprint(rpc: &Rpc, account: u64, chat: u64) -> Result<Option<String>> {
    let info = rpc
        .call("get_basic_chat_info", json!([account, chat]))
        .await?;
    if info.get("chatType").and_then(Value::as_str) != Some("Single") {
        return Ok(None);
    }
    let members = rpc
        .call("get_chat_contacts", json!([account, chat]))
        .await?;
    let others: Vec<u64> = members
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_u64)
                .filter(|id| *id > LAST_SPECIAL_ID)
                .collect()
        })
        .unwrap_or_default();
    match others.as_slice() {
        [contact] => contact_fingerprint(rpc, account, *contact).await,
        _ => Ok(None),
    }
}

async fn inspect(rpc: &Rpc, account: u64, id: u64) -> Result<Inspected> {
    let message = rpc.call("get_message", json!([account, id])).await?;
    let mut inspected = Inspected::from_message(&message)?;
    let chat = rpc
        .call("get_basic_chat_info", json!([account, inspected.chat_id]))
        .await?;
    inspected.is_single_chat = chat.get("chatType").and_then(Value::as_str) == Some("Single");
    let info = rpc.call("get_message_info", json!([account, id])).await?;
    inspected.encrypted = info
        .as_str()
        .is_some_and(|text| text.contains(", Encrypted"));
    inspected.fingerprint = contact_fingerprint(rpc, account, inspected.sender_id).await?;
    Ok(inspected)
}

async fn event_loop(rpc: Arc<Rpc>, notify: Arc<Notify>) {
    loop {
        let event = match rpc.call("get_next_event", json!([])).await {
            Ok(event) => event,
            Err(error) => {
                warn!("Delta Chat event stream ended: {error:#}");
                notify.notify_waiters();
                return;
            }
        };
        let payload = event.get("event").unwrap_or(&Value::Null);
        match payload.get("kind").and_then(Value::as_str) {
            Some("IncomingMsg" | "IncomingMsgBunch" | "MsgsChanged") => notify.notify_waiters(),
            Some("Error") => warn!(
                "Delta Chat: {}",
                payload
                    .get("msg")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
            ),
            _ => {}
        }
    }
}

// ----- CLI: setup, pair, contacts -----

fn cli_settings(cfg: &Config) -> Result<DeltaChatConfig> {
    cfg.deltachat
        .clone()
        .context("add a [deltachat] section to the config first")
}

fn env_secret(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .with_context(|| format!("environment variable {name} is not set"))
}

async fn open_cli(cfg: &Config) -> Result<(Arc<Rpc>, u64, DeltaChatConfig)> {
    let settings = cli_settings(cfg)?;
    let rpc = Rpc::spawn(&settings.rpc_server, &data_dir(cfg, &settings))?;
    let account = existing_account(&rpc)
        .await?
        .context("Delta Chat account is not set up; run `push deltachat setup` first")?;
    if !is_configured(&rpc, account).await? {
        bail!("Delta Chat account is not configured; run `push deltachat setup` first");
    }
    Ok((rpc, account, settings))
}

async fn self_addr(rpc: &Rpc, account: u64) -> Result<String> {
    let transports = rpc.call("list_transports", json!([account])).await?;
    Ok(transports
        .as_array()
        .and_then(|list| list.first())
        .and_then(|first| first.get("addr"))
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string())
}

/// `push deltachat setup`: create and configure the account.
pub async fn setup(cfg: &Config) -> Result<()> {
    let settings = cli_settings(cfg)?;
    let rpc = Rpc::spawn(&settings.rpc_server, &data_dir(cfg, &settings))?;
    let existing = existing_account(&rpc).await?;
    if let Some(account) = existing {
        if is_configured(&rpc, account).await? {
            apply_bot_settings(&rpc, account, &settings).await?;
            println!(
                "Delta Chat account already configured: {}",
                self_addr(&rpc, account).await?
            );
            return Ok(());
        }
    }
    // Read the secret before creating anything, so a missing variable
    // leaves no half-made account behind.
    let transport = if let Some(env) = &settings.account_qr_env {
        Transport::Qr(env_secret(env)?)
    } else if let (Some(addr), Some(env)) = (&settings.addr, &settings.password_env) {
        Transport::Login(addr.clone(), env_secret(env)?)
    } else {
        bail!("set deltachat.account_qr_env or deltachat.addr with deltachat.password_env");
    };
    let account = match existing {
        Some(account) => account,
        None => rpc
            .call("add_account", json!([]))
            .await?
            .as_u64()
            .context("Delta Chat add_account returned no id")?,
    };
    println!("configuring the Delta Chat account (this can take a minute)...");
    match transport {
        Transport::Qr(qr) => {
            rpc.call("add_transport_from_qr", json!([account, qr]))
                .await?;
        }
        Transport::Login(addr, password) => {
            rpc.call(
                "add_or_update_transport",
                json!([account, {"addr": addr, "password": password}]),
            )
            .await?;
        }
    }
    apply_bot_settings(&rpc, account, &settings).await?;
    println!(
        "Delta Chat account ready: {}",
        self_addr(&rpc, account).await?
    );
    println!("next: run `push deltachat pair` and scan the code with your Delta Chat app");
    Ok(())
}

enum Transport {
    Qr(String),
    Login(String, String),
}

async fn is_configured(rpc: &Rpc, account: u64) -> Result<bool> {
    Ok(rpc
        .call("is_configured", json!([account]))
        .await?
        .as_bool()
        .unwrap_or(false))
}

/// `push deltachat pair`: show an invitation and wait for a verified contact.
pub async fn pair(cfg: &Config) -> Result<()> {
    let (rpc, account, settings) = open_cli(cfg).await?;
    apply_bot_settings(&rpc, account, &settings).await?;
    rpc.call("start_io", json!([account])).await?;
    let link = rpc
        .call("get_chat_securejoin_qr_code", json!([account, null]))
        .await?;
    let link = link.as_str().context("Delta Chat returned no invitation")?;
    let svg = rpc.call("create_qr_svg", json!([account, link])).await?;
    let svg_path = data_dir(cfg, &settings).join("invite.svg");
    if let Some(svg) = svg.as_str() {
        std::fs::write(&svg_path, svg).context("write invitation QR code")?;
    }
    println!("Open this invitation in Delta Chat (scan the QR code or paste the link):\n");
    println!("  {link}\n");
    println!("QR code image: {}", svg_path.display());
    println!("waiting for the contact to join (Ctrl-C to stop)...");
    let joined = tokio::time::timeout(PAIR_TIMEOUT, async {
        loop {
            let event = rpc.call("get_next_event", json!([])).await?;
            let payload = event.get("event").unwrap_or(&Value::Null);
            if payload.get("kind").and_then(Value::as_str) == Some("SecurejoinInviterProgress")
                && payload.get("progress").and_then(Value::as_u64) == Some(1000)
            {
                if let Some(contact) = payload.get("contactId").and_then(Value::as_u64) {
                    return Ok::<u64, anyhow::Error>(contact);
                }
            }
        }
    })
    .await
    .context("no contact joined within 15 minutes")??;
    let contact = rpc.call("get_contact", json!([account, joined])).await?;
    let fingerprint = contact_fingerprint(&rpc, account, joined).await?;
    let address = contact
        .get("address")
        .and_then(Value::as_str)
        .unwrap_or("?");
    match fingerprint {
        Some(fp) => {
            let allowed = settings.allowed_set().contains(&fp);
            println!("\nverified contact: {address}");
            println!("fingerprint:      {}", format_fingerprint(&fp));
            if allowed {
                println!("this fingerprint is already in deltachat.allowed_fingerprints");
            } else {
                println!("\nTo allow it, add to [deltachat] in your config:\n");
                println!("  allowed_fingerprints = [\"{fp}\"]\n");
                println!("Compare it with the fingerprint your app shows under the contact's encryption info.");
            }
        }
        None => println!("\ncontact {address} joined but has no key; it will not be allowed"),
    }
    let _ = rpc.call("stop_io", json!([account])).await;
    Ok(())
}

/// One row of `push deltachat contacts`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ContactRow {
    pub address: String,
    pub name: String,
    pub fingerprint: Option<String>,
    pub allowed: bool,
    pub chat_id: Option<u64>,
}

/// `push deltachat contacts`: list contacts and whether each is allowed.
pub async fn contacts(cfg: &Config) -> Result<Vec<ContactRow>> {
    let (rpc, account, settings) = open_cli(cfg).await?;
    let allowed = settings.allowed_set();
    let ids = rpc
        .call("get_contact_ids", json!([account, 0, null]))
        .await?;
    let mut rows = Vec::new();
    for id in ids
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .filter(|id| *id > LAST_SPECIAL_ID)
    {
        let contact = rpc.call("get_contact", json!([account, id])).await?;
        let fingerprint = contact_fingerprint(&rpc, account, id).await?;
        let chat_id = rpc
            .call("get_chat_id_by_contact_id", json!([account, id]))
            .await?
            .as_u64();
        rows.push(ContactRow {
            address: contact
                .get("address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            name: contact
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            allowed: fingerprint.as_ref().is_some_and(|fp| allowed.contains(fp)),
            fingerprint,
            chat_id,
        });
    }
    Ok(rows)
}

/// For `push doctor`: the RPC server version, or why it cannot run.
/// Oldest `deltachat-rpc-server` whose JSON-RPC API Push was tested against.
/// 2.69 fails `create_qr_svg` with a different argument count.
pub(crate) const MIN_RPC_SERVER_VERSION: (u64, u64) = (2, 73);

/// Rejects a `--version` string older than [`MIN_RPC_SERVER_VERSION`].
pub(crate) fn check_rpc_server_version(version: &str) -> Result<()> {
    let token = version
        .split_whitespace()
        .find(|part| {
            part.trim_start_matches('v')
                .starts_with(|c: char| c.is_ascii_digit())
        })
        .with_context(|| format!("cannot read deltachat-rpc-server version {version:?}"))?;
    let mut parts = token
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u64>());
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        bail!("cannot read deltachat-rpc-server version {version:?}");
    };
    let (min_major, min_minor) = MIN_RPC_SERVER_VERSION;
    if (major, minor) < (min_major, min_minor) {
        bail!(
            "deltachat-rpc-server {token} is too old; Push needs {min_major}.{min_minor} or newer"
        );
    }
    Ok(())
}

pub(crate) fn rpc_server_version(program: &str) -> Result<String> {
    let output = std::process::Command::new(program)
        .arg("--version")
        .output()
        .with_context(|| format!("run {program} --version"))?;
    if !output.status.success() {
        bail!("{program} --version failed");
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        Ok(String::from_utf8_lossy(&output.stderr).trim().to_string())
    } else {
        Ok(stdout)
    }
}
