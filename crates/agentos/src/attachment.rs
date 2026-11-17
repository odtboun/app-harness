//! Attachments — the runtime's half of `leftspin-harness/docs/MEDIA.md`.
//!
//! An attachment is a **reference plus metadata**: the bytes live in the blob store,
//! the journal and the prompt only ever see `{id, modality, mime, name, bytes, width,
//! height, duration_ms}` (MEDIA.md §2, §10.2). That is the whole reason media does not
//! destroy the prefix cache: nothing here is part of the app prefix (§2.2 of the
//! runtime contract), so an upload cannot move `app_prefix_hash`.
//!
//! Dimension/duration probing is deliberately narrow. There is no `image` crate and no
//! ffmpeg on either side of this contract (MEDIA.md §11), so the runtime takes what the
//! client declares and otherwise parses only what is trivial and honest:
//!
//! * **PNG** — width/height straight out of the IHDR chunk (`providers::png`).
//! * **WAV** — duration from the RIFF `fmt `/`data` chunks (`providers::wav`).
//! * **everything else** — `null`. A guessed number would be worse than no number,
//!   because it would end up in a cost calculation.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::Config;
use crate::db::{self, Tenant};
use crate::AppError;

pub const MAX_ATTACHMENTS_PER_RUN: usize = 8;
pub const MAX_ATTACHMENT_BYTES: i64 = 20 * 1024 * 1024;
pub const MAX_TOTAL_BYTES_PER_RUN: i64 = 64 * 1024 * 1024;

/// How long the URL a vendor receives stays valid. Long enough for a queue job that spends
/// minutes waiting (a presigned URL that expires mid-job is a 403 from the provider's
/// fetcher, not a runtime error), short enough that a leaked URL is not a permanent one.
pub const VENDOR_URL_TTL_SECONDS: u64 = 60 * 60 * 6;

pub const IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
pub const AUDIO_MIMES: &[&str] = &["audio/wav", "audio/mpeg", "audio/mp4", "audio/ogg"];
pub const VIDEO_MIMES: &[&str] = &["video/mp4", "video/webm"];

/// One attachment, exactly the field names in MEDIA.md §2.
///
/// `data` is the resolved bytes and never serialises: a journal row, a run input or an
/// event that carried megabytes would break invariant §10.2.
#[derive(Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: Uuid,
    pub modality: String,
    pub mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip)]
    pub data: Option<Vec<u8>>,
}

impl std::fmt::Debug for Attachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attachment")
            .field("id", &self.id)
            .field("modality", &self.modality)
            .field("mime", &self.mime)
            .field("bytes", &self.bytes)
            .field("data_len", &self.data.as_ref().map(|d| d.len()))
            .finish()
    }
}

impl Attachment {
    pub fn new(id: Uuid, modality: &str, mime: &str) -> Self {
        Self {
            id,
            modality: modality.to_string(),
            mime: mime.to_string(),
            name: None,
            bytes: None,
            width: None,
            height: None,
            duration_ms: None,
            url: None,
            data: None,
        }
    }

    pub fn is_image(&self) -> bool {
        self.modality == "image"
    }

    pub fn is_audio(&self) -> bool {
        self.modality == "audio"
    }

    pub fn is_video(&self) -> bool {
        self.modality == "video"
    }

    /// What the model sees in the tail: name plus canonical metadata, no bytes.
    pub fn meta_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".into(), json!(self.id));
        map.insert("modality".into(), json!(self.modality));
        map.insert("mime".into(), json!(self.mime));
        if let Some(bytes) = self.bytes {
            map.insert("bytes".into(), json!(bytes));
        }
        if let Some(width) = self.width {
            map.insert("width".into(), json!(width));
        }
        if let Some(height) = self.height {
            map.insert("height".into(), json!(height));
        }
        if let Some(duration_ms) = self.duration_ms {
            map.insert("duration_ms".into(), json!(duration_ms));
        }
        Value::Object(map)
    }

    /// Cache identity: two requests with the same text and *different* images must not
    /// share an answer, so the digest of the bytes is part of the key (see
    /// `providers::cache`). Falls back to the id when only metadata is available.
    pub fn identity(&self) -> Value {
        let digest = match &self.data {
            Some(bytes) => crate::prompt::sha256_hex(&String::from_utf8_lossy(bytes)),
            None => self.url.clone().unwrap_or_else(|| self.id.to_string()),
        };
        json!({
            "id": self.id,
            "mime": self.mime,
            "modality": self.modality,
            "bytes": self.bytes,
            "digest": digest,
        })
    }
}

pub fn mimes_for(modality: &str) -> Option<&'static [&'static str]> {
    match modality {
        "image" => Some(IMAGE_MIMES),
        "audio" => Some(AUDIO_MIMES),
        "video" => Some(VIDEO_MIMES),
        _ => None,
    }
}

/// The mime allowlist from MEDIA.md §7, enforced at the upload boundary.
pub fn validate_mime(modality: &str, mime: &str) -> Result<(), AppError> {
    let Some(allowed) = mimes_for(modality) else {
        return Err(AppError::media_invalid(format!(
            "unknown modality '{modality}' (expected image, audio or video)"
        )));
    };
    if !allowed.contains(&mime) {
        return Err(AppError::media_invalid(format!(
            "mime '{mime}' is not allowed for {modality} (expected one of {allowed:?})"
        )));
    }
    Ok(())
}

pub fn check_size(len: usize) -> Result<(), AppError> {
    if len as i64 > MAX_ATTACHMENT_BYTES {
        return Err(AppError::media_too_large(format!(
            "attachment is {len} bytes; the limit is {MAX_ATTACHMENT_BYTES}"
        )));
    }
    Ok(())
}

pub fn check_run_limits(attachments: &[Attachment]) -> Result<(), AppError> {
    if attachments.len() > MAX_ATTACHMENTS_PER_RUN {
        return Err(AppError::media_too_large(format!(
            "{} attachments; the limit per run is {MAX_ATTACHMENTS_PER_RUN}",
            attachments.len()
        )));
    }
    let total: i64 = attachments.iter().filter_map(|a| a.bytes).sum();
    if total > MAX_TOTAL_BYTES_PER_RUN {
        return Err(AppError::media_too_large(format!(
            "attachments total {total} bytes; the limit per run is {MAX_TOTAL_BYTES_PER_RUN}"
        )));
    }
    Ok(())
}

/// Fill in what can be derived honestly from the bytes themselves.
pub fn probe(bytes: &[u8], modality: &str, mime: &str) -> (Option<u32>, Option<u32>, Option<i64>) {
    match (modality, mime) {
        ("image", "image/png") => match crate::providers::png::dimensions(bytes) {
            Some((w, h)) => (Some(w), Some(h), None),
            None => (None, None, None),
        },
        ("audio", "audio/wav") => (None, None, crate::providers::wav::duration_ms(bytes)),
        _ => (None, None, None),
    }
}

/// MEDIA.md §4, byte for byte: one block per attachment, after the request.
pub fn tail(message: &str, attachments: &[Attachment]) -> String {
    if attachments.is_empty() {
        return message.to_string();
    }
    let mut out = format!("# Request\n\n{message}");
    for attachment in attachments {
        let name = attachment
            .name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .map(sanitize_name)
            .unwrap_or_else(|| attachment.id.to_string());
        out.push_str(&format!(
            "\n\n# Attachment: {name}\n\n{}",
            crate::prompt::canonical_json(&attachment.meta_json())
        ));
    }
    out
}

fn sanitize_name(name: &str) -> String {
    name.replace(['\r', '\n'], " ").trim().to_string()
}

/// Resolve artifact ids to attachments inside the caller's tenant scope.
///
/// **This is the RLS trap in reverse.** An unscoped query would return zero rows and
/// the run would silently go ahead with no media; an unknown or foreign id must be a
/// `404`, never an empty list.
pub async fn resolve(
    pool: &PgPool,
    tenant: &Tenant,
    cfg: &Config,
    blobs: &dyn crate::blobs::BlobStore,
    ids: &[Uuid],
    allowed_kinds: &[&str],
) -> Result<Vec<Attachment>, AppError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if ids.len() > MAX_ATTACHMENTS_PER_RUN {
        return Err(AppError::media_too_large(format!(
            "{} attachments; the limit per run is {MAX_ATTACHMENTS_PER_RUN}",
            ids.len()
        )));
    }
    let user_id = tenant
        .require_user_id()
        .map_err(|_| AppError::Forbidden("attachments require a user session".into()))?;

    let rows: Vec<(Uuid, String, String, i64, Value, String)> = {
        let mut tx = db::begin(pool, tenant).await?;
        let rows = sqlx::query_as(
            "select id, kind, content_type, size, meta, storage_key from artifacts
              where app_id = $1 and user_id = $2 and id = any($3)",
        )
        .bind(tenant.app_id)
        .bind(user_id)
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows
    };

    let mut out: Vec<Attachment> = Vec::with_capacity(ids.len());
    for id in ids {
        let Some((_, kind, content_type, size, meta, _storage_key)) =
            rows.iter().find(|r| r.0 == *id)
        else {
            return Err(AppError::NotFound(format!("attachment not found: {id}")));
        };
        if !allowed_kinds.contains(&kind.as_str()) {
            return Err(AppError::NotFound(format!(
                "attachment not found: {id} (an artifact of kind '{kind}' is not attachable here)"
            )));
        }
        let modality = meta
            .get("modality")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| modality_from_mime(content_type))
            .ok_or_else(|| {
                AppError::media_invalid(format!("artifact {id} has no media modality"))
            })?;
        let mut attachment = Attachment::new(*id, &modality, content_type);
        attachment.name = meta
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        attachment.bytes = meta.get("bytes").and_then(|v| v.as_i64()).or(Some(*size));
        attachment.width = meta.get("width").and_then(|v| v.as_u64()).map(|v| v as u32);
        attachment.height = meta
            .get("height")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);
        attachment.duration_ms = meta.get("duration_ms").and_then(|v| v.as_i64());
        out.push(attachment);
    }
    // The url a vendor will fetch is minted last, from the storage keys the same scoped read
    // already produced.
    let keys: Vec<(Uuid, String)> = rows
        .iter()
        .map(|(id, _, _, _, _, key)| (*id, key.clone()))
        .collect();
    mint_urls(cfg, tenant.app_id, blobs, &keys, &mut out).await;
    check_run_limits(&out)?;
    Ok(out)
}

/// One place that decides what URL a third party gets for an attachment: a presigned GET on
/// the deployment's own bucket when the backend can produce one, the runtime's signed
/// artifact URL otherwise. Never a failure — a run with an unreachable URL is a provider
/// error with a message, which is better than a run that cannot start.
async fn mint_urls(
    cfg: &Config,
    app_id: Uuid,
    blobs: &dyn crate::blobs::BlobStore,
    keys: &[(Uuid, String)],
    attachments: &mut [Attachment],
) {
    for attachment in attachments.iter_mut() {
        let runtime_url = crate::workflows::artifact_url(cfg, app_id, attachment.id);
        let key = keys
            .iter()
            .find(|(id, _)| *id == attachment.id)
            .map(|(_, key)| key.as_str());
        // The vendor takes a url and never bytes, and a phone's upload has no public url of
        // its own. A presigned GET on the deployment's own bucket is the smallest honest seam:
        // read-only, expiring, and revocable by rotating the key — no copy at the vendor, no
        // second upload API.
        let url = match key {
            Some(key) => match blobs
                .presigned_get(key, std::time::Duration::from_secs(VENDOR_URL_TTL_SECONDS))
                .await
            {
                Ok(Some(presigned)) => presigned,
                Ok(None) => runtime_url,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        artifact = %attachment.id,
                        "presign failed; handing the vendor the artifact url instead"
                    );
                    runtime_url
                }
            },
            None => runtime_url,
        };
        attachment.url = Some(url);
    }
}

/// Mint the URLs for attachments a run already carries by id — the journal keeps ids and
/// metadata only, because a signed URL would expire between attempts, so a resumed run gets a
/// fresh one here instead of replaying a dead link.
pub async fn vendor_urls(
    pool: &PgPool,
    tenant: &Tenant,
    cfg: &Config,
    blobs: &dyn crate::blobs::BlobStore,
    attachments: &mut [Attachment],
) -> Result<(), AppError> {
    if attachments.is_empty() {
        return Ok(());
    }
    let user_id = tenant
        .require_user_id()
        .map_err(|_| AppError::Forbidden("attachments require a user session".into()))?;
    let ids: Vec<Uuid> = attachments.iter().map(|a| a.id).collect();
    let keys: Vec<(Uuid, String)> = {
        let mut tx = db::begin(pool, tenant).await?;
        let rows = sqlx::query_as(
            "select id, storage_key from artifacts
              where app_id = $1 and user_id = $2 and id = any($3)",
        )
        .bind(tenant.app_id)
        .bind(user_id)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows
    };
    mint_urls(cfg, tenant.app_id, blobs, &keys, attachments).await;
    Ok(())
}

pub fn modality_from_mime(mime: &str) -> Option<String> {
    for modality in ["image", "audio", "video"] {
        if mime.starts_with(&format!("{modality}/")) {
            return Some(modality.to_string());
        }
    }
    None
}

/// Load the bytes for attachments that need them (provider parts, transcription).
///
/// Reads the storage key from the artifact row rather than trusting the client, and
/// stays inside the tenant transaction for the same reason everything else does.
pub async fn hydrate(
    pool: &PgPool,
    tenant: &Tenant,
    blobs: &dyn crate::blobs::BlobStore,
    attachments: &mut [Attachment],
) -> Result<(), AppError> {
    let missing: Vec<Uuid> = attachments
        .iter()
        .filter(|a| a.data.is_none())
        .map(|a| a.id)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let user_id = tenant.require_user_id()?;
    let rows: Vec<(Uuid, String)> = {
        let mut tx = db::begin(pool, tenant).await?;
        let rows = sqlx::query_as(
            "select id, storage_key from artifacts
              where app_id = $1 and user_id = $2 and id = any($3)",
        )
        .bind(tenant.app_id)
        .bind(user_id)
        .bind(&missing)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows
    };
    for attachment in attachments.iter_mut() {
        if attachment.data.is_some() {
            continue;
        }
        let Some((_, key)) = rows.iter().find(|r| r.0 == attachment.id) else {
            return Err(AppError::NotFound(format!(
                "attachment not found: {}",
                attachment.id
            )));
        };
        let bytes = blobs
            .get(key)
            .await
            .map_err(|e| AppError::Other(anyhow::anyhow!("blob get: {e}")))?;
        attachment.bytes = Some(bytes.len() as i64);
        attachment.data = Some(bytes);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{gif, png, wav};

    fn uploaded(modality: &str, mime: &str, bytes: Vec<u8>) -> Attachment {
        let mut a = Attachment::new(Uuid::new_v4(), modality, mime);
        a.bytes = Some(bytes.len() as i64);
        a.data = Some(bytes);
        a
    }

    #[test]
    fn the_mime_allowlist_is_the_one_in_the_spec() {
        assert!(validate_mime("image", "image/png").is_ok());
        assert!(validate_mime("image", "image/svg+xml").is_err());
        assert!(validate_mime("audio", "audio/wav").is_ok());
        assert!(validate_mime("audio", "video/mp4").is_err());
        assert!(validate_mime("video", "video/webm").is_ok());
        let err = validate_mime("hologram", "image/png").unwrap_err();
        assert_eq!(err.code(), "media_invalid");
    }

    #[test]
    fn png_dimensions_come_from_the_header() {
        let bytes = png::render_abstract(7, 0, 24, 16);
        assert_eq!(png::dimensions(&bytes), Some((24, 16)));
        assert_eq!(
            probe(&bytes, "image", "image/png"),
            (Some(24), Some(16), None)
        );
        // a GIF is not a PNG, and the runtime does not pretend to parse it
        assert_eq!(
            probe(&gif::flat_frame(4, 4), "image", "image/gif"),
            (None, None, None)
        );
    }

    #[test]
    fn wav_duration_comes_from_the_header() {
        let bytes = wav::encode_pcm16_mono(&vec![0i16; 4000], 8000);
        assert_eq!(probe(&bytes, "audio", "audio/wav").2, Some(500));
    }

    #[test]
    fn a_tail_block_is_metadata_only_and_after_the_request() {
        let mut png_attachment = uploaded("image", "image/png", png::render_abstract(1, 0, 8, 8));
        png_attachment.name = Some("receipt.png".into());
        let text = tail("what is wrong with this receipt", &[png_attachment.clone()]);
        assert!(text.starts_with("# Request\n\nwhat is wrong with this receipt"));
        assert!(text.contains("\n\n# Attachment: receipt.png\n\n{"));
        assert!(text.contains("\"modality\":\"image\""));
        assert!(text.contains("\"mime\":\"image/png\""));
        // bytes never appear in the tail, only their length
        assert!(!text.contains("iVBORw0KGgo"));
        assert!(!text.contains(&String::from_utf8_lossy(&png_attachment.data.unwrap())[..8]));
    }

    #[test]
    fn no_attachments_means_the_message_is_untouched() {
        assert_eq!(tail("hello", &[]), "hello");
    }

    #[test]
    fn the_name_falls_back_to_the_id_and_never_breaks_the_block() {
        let mut a = uploaded("audio", "audio/wav", wav::encode_pcm16_mono(&[0; 8], 8000));
        a.name = Some("line\nbreak.wav".into());
        let text = tail("x", &[a.clone()]);
        assert!(text.contains("# Attachment: line break.wav"));

        a.name = None;
        let text = tail("x", &[a.clone()]);
        assert!(text.contains(&format!("# Attachment: {}", a.id)));
    }

    #[test]
    fn identity_separates_two_different_images() {
        let a = uploaded("image", "image/png", png::render_abstract(1, 0, 8, 8));
        let b = uploaded("image", "image/png", png::render_abstract(2, 1, 8, 8));
        assert_ne!(a.identity(), b.identity());
        assert_eq!(a.identity(), a.identity());
    }

    #[test]
    fn run_limits_are_enforced_at_the_boundary() {
        let many: Vec<Attachment> = (0..MAX_ATTACHMENTS_PER_RUN + 1)
            .map(|i| {
                let mut a = Attachment::new(Uuid::new_v4(), "image", "image/png");
                a.bytes = Some(i as i64);
                a
            })
            .collect();
        let err = check_run_limits(&many).unwrap_err();
        assert_eq!(err.code(), "media_too_large");

        let big = vec![Attachment {
            bytes: Some(MAX_TOTAL_BYTES_PER_RUN + 1),
            ..Attachment::new(Uuid::new_v4(), "video", "video/mp4")
        }];
        assert_eq!(
            check_run_limits(&big).unwrap_err().code(),
            "media_too_large"
        );
    }
}
