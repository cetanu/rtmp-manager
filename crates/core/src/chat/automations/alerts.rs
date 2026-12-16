//! Validated script actions and the shared media library.
use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::broadcast;

pub const MAX_MEDIA_BYTES: usize = 10 * 1024 * 1024;

#[derive(Clone)]
pub struct AlertQueue {
    db: toasty::Db,
    sender: broadcast::Sender<Alert>,
    state: Arc<Mutex<QueueState>>,
}

#[derive(Default)]
enum QueueState {
    #[default]
    Idle,
    Playing {
        current: Alert,
        waiting: VecDeque<Alert>,
    },
}

impl QueueState {
    fn contains_media(&self, name: &str) -> bool {
        match self {
            Self::Idle => false,
            Self::Playing { current, waiting } => std::iter::once(current)
                .chain(waiting.iter())
                .any(|queued| names(queued).any(|existing| existing == name)),
        }
    }

    fn is_backlog_full(&self) -> bool {
        matches!(self, Self::Playing { waiting, .. } if waiting.len() >= 64)
    }
}

const MEDIA_LOOKUP_CHUNK_SIZE: usize = 500;

fn names(alert: &Alert) -> impl Iterator<Item = &str> {
    [&alert.image, &alert.video, &alert.sound]
        .into_iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
}

fn distinct_referenced_names(alerts: &[Alert]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut referenced = Vec::new();
    for alert in alerts {
        for name in names(alert) {
            if seen.insert(name) {
                referenced.push(name.to_owned());
            }
        }
    }
    referenced
}

async fn load_restricted_media(db: &toasty::Db, names: &[String]) -> Result<HashSet<String>> {
    let mut restricted = HashSet::new();
    for chunk in names.chunks(MEDIA_LOOKUP_CHUNK_SIZE) {
        let rows = Media::filter(
            Media::fields()
                .name()
                .in_list(chunk.to_vec())
                .and(Media::fields().allow_repeats().eq(false)),
        )
        .select(Media::fields().name())
        .exec(&mut db.clone())
        .await?;
        restricted.extend(rows);
    }
    Ok(restricted)
}

impl AlertQueue {
    pub fn new(db: toasty::Db) -> Self {
        Self {
            db,
            sender: broadcast::channel(128).0,
            state: Arc::new(Mutex::new(QueueState::default())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Alert> {
        self.sender.subscribe()
    }

    pub async fn enqueue(&self, alerts: Vec<Alert>) -> Result<usize> {
        let listeners = self.sender.receiver_count();
        if listeners == 0 || alerts.is_empty() {
            return Ok(0);
        }
        let referenced = distinct_referenced_names(&alerts);
        let restricted = if referenced.is_empty() {
            HashSet::new()
        } else {
            load_restricted_media(&self.db, &referenced).await?
        };
        let mut state = self.state.lock().unwrap();
        let mut accepted = false;
        for alert in alerts {
            let duplicate = names(&alert)
                .any(|name| restricted.contains(name) && state.contains_media(name));
            if duplicate || state.is_backlog_full() {
                continue;
            }
            accepted = true;
            match &mut *state {
                QueueState::Idle => {
                    let _ = self.sender.send(alert.clone());
                    *state = QueueState::Playing {
                        current: alert,
                        waiting: VecDeque::new(),
                    };
                    let queue = self.clone();
                    tokio::spawn(async move {
                        queue.run().await;
                    });
                }
                QueueState::Playing { waiting, .. } => {
                    waiting.push_back(alert);
                }
            }
        }
        Ok(if accepted { listeners } else { 0 })
    }

    async fn run(self) {
        loop {
            let duration = {
                let state = self.state.lock().unwrap();
                match &*state {
                    QueueState::Playing { current, .. } => current.duration_ms,
                    QueueState::Idle => return,
                }
            };
            tokio::time::sleep(Duration::from_millis(duration)).await;
            let mut state = self.state.lock().unwrap();
            let QueueState::Playing { current, waiting } = &mut *state else {
                return;
            };
            let mut next_playing = None;
            while let Some(next) = waiting.pop_front() {
                if self.sender.send(next.clone()).is_ok() {
                    next_playing = Some(next);
                    break;
                }
            }
            match next_playing {
                Some(next) => *current = next,
                None => {
                    *state = QueueState::Idle;
                    return;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alert {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub video: String,
    #[serde(default)]
    pub sound: String,
    #[serde(default)]
    pub position: Option<AlertPosition>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertPosition {
    pub x: i8,
    pub y: i8,
    pub width: u8,
    pub height: u8,
}

impl Alert {
    pub fn validate(&self) -> Result<()> {
        if let Some(position) = &self.position {
            ensure!(
                position.width > 0
                    && position.height > 0
                    && 2 * i16::from(position.x).abs() + i16::from(position.width) <= 100
                    && 2 * i16::from(position.y).abs() + i16::from(position.height) <= 100,
                "Alert position must fit within the canvas (center offsets and dimensions are percentages)"
            );
        }
        ensure!(self.text.len() <= 4096, "Alert text exceeds 4 KiB");
        ensure!(
            (250..=60_000).contains(&self.duration_ms),
            "Alert duration must be 250–60,000 ms"
        );
        ensure!(
            !self.text.trim().is_empty()
                || !self.image.is_empty()
                || !self.video.is_empty()
                || !self.sound.is_empty(),
            "Alert must contain text, an image, a video or a sound"
        );
        for name in [&self.image, &self.video, &self.sound] {
            if !name.is_empty() {
                validate_name(name)?;
            }
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 120
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "Media names must be 1–120 ASCII letters, numbers, dots, dashes or underscores"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedMedia {
    pub name: String,
    pub content_type: String,
    pub data: String,
    #[serde(default = "default_allow_repeats")]
    pub allow_repeats: bool,
}

fn default_allow_repeats() -> bool {
    true
}

#[derive(Debug, toasty::Model)]
#[table = "automation_media"]
#[index(name = "index_automation_media_name_etag", name, etag)]
pub struct Media {
    #[key]
    pub name: String,
    pub content_type: String,
    pub data: String,
    pub allow_repeats: bool,
    pub etag: String,
}

pub async fn export_all(db: &toasty::Db) -> Result<Vec<ExportedMedia>> {
    let mut items: Vec<ExportedMedia> = Media::all()
        .exec(&mut db.clone())
        .await?
        .into_iter()
        .map(|media| ExportedMedia {
            name: media.name,
            content_type: media.content_type,
            data: media.data,
            allow_repeats: media.allow_repeats,
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

pub async fn list(db: &toasty::Db) -> Result<Vec<Media>> {
    // Avoid loading media bodies to list the library.
    Ok(Media::all()
        .select((
            Media::fields().name(),
            Media::fields().content_type(),
            Media::fields().allow_repeats(),
        ))
        .exec(&mut db.clone())
        .await?
        .into_iter()
        .map(|(name, content_type, allow_repeats)| Media {
            name,
            content_type,
            data: String::new(),
            allow_repeats,
            etag: String::new(),
        })
        .collect())
}

pub async fn get(db: &toasty::Db, name: &str) -> Result<Media> {
    validate_name(name)?;
    Media::filter(Media::fields().name().eq(name))
        .first()
        .exec(&mut db.clone())
        .await?
        .ok_or_else(|| anyhow!("Media '{name}' does not exist"))
}

/// Fetches only the stored ETag metadata for a media asset without loading its body.
/// Returns `Ok(None)` when the asset exists with an unpopulated legacy ETag.
pub async fn get_etag(db: &toasty::Db, name: &str) -> Result<Option<String>> {
    validate_name(name)?;
    // Force SQLite to use the covering `(name, etag)` index so conditional lookups
    // never traverse the overflow pages of the large `data` column.
    let rows = toasty::sql::query(
        "SELECT etag FROM automation_media INDEXED BY index_automation_media_name_etag WHERE name = ?1 LIMIT 1",
    )
    .bind(name)
    .exec(&mut db.clone())
    .await?;
    let row = rows
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Media '{name}' does not exist"))?;
    let etag = match row {
        toasty::stmt::Value::String(etag) => etag,
        toasty::stmt::Value::Record(mut record) => match record.fields.drain(..).next() {
            Some(toasty::stmt::Value::String(etag)) => etag,
            other => return Err(anyhow!("Unexpected ETag column value: {other:?}")),
        },
        other => return Err(anyhow!("Unexpected ETag row value: {other:?}")),
    };
    Ok((!etag.is_empty()).then_some(etag))
}

pub fn compute_etag(content_type: &str, data: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(content_type.as_bytes());
    hasher.update([0]);
    hasher.update(data.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(66);
    hex.push('"');
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

pub fn etag(media: &Media) -> String {
    if !media.etag.is_empty() {
        return media.etag.clone();
    }
    compute_etag(&media.content_type, &media.data)
}

/// Returns the validator paired with `media`, computing and backfilling it if the row
/// predates stored ETags.
pub async fn resolve_etag(db: &toasty::Db, media: &Media) -> String {
    if !media.etag.is_empty() {
        return media.etag.clone();
    }
    let computed = compute_etag(&media.content_type, &media.data);
    let _ = Media::filter(
        Media::fields()
            .name()
            .eq(media.name.as_str())
            .and(Media::fields().etag().eq("")),
    )
    .update()
    .etag(computed.as_str())
    .exec(&mut db.clone())
    .await;
    computed
}

pub async fn validate_media(db: &toasty::Db, alerts: &[Alert]) -> Result<()> {
    let referenced = distinct_referenced_names(alerts);
    if referenced.is_empty() {
        return Ok(());
    }
    let mut content_types = HashMap::with_capacity(referenced.len());
    for chunk in referenced.chunks(MEDIA_LOOKUP_CHUNK_SIZE) {
        let rows = Media::filter(Media::fields().name().in_list(chunk.to_vec()))
            .select((Media::fields().name(), Media::fields().content_type()))
            .exec(&mut db.clone())
            .await?;
        for (name, content_type) in rows {
            content_types.insert(name, content_type);
        }
    }
    for alert in alerts {
        for (name, prefix) in [
            (&alert.image, "image/"),
            (&alert.video, "video/"),
            (&alert.sound, "audio/"),
        ] {
            if name.is_empty() {
                continue;
            }
            ensure!(
                content_types
                    .get(name.as_str())
                    .is_some_and(|content_type| content_type.starts_with(prefix)),
                "Missing or incorrect media type: {name}"
            );
        }
    }
    Ok(())
}

fn detect_content_type(name: &str, bytes: &[u8]) -> Result<&'static str> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_MEDIA_BYTES,
        "Media must be 1 byte–10 MiB"
    );
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok("image/png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Ok("image/gif")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Ok("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Ok("image/webp")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        Ok("audio/wav")
    } else if bytes.starts_with(b"OggS") {
        Ok("audio/ogg")
    } else if bytes.len() >= 12
        && bytes.get(4..8) == Some(b"ftyp")
        && name.to_ascii_lowercase().ends_with(".mp4")
    {
        Ok("video/mp4")
    } else if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0)
    {
        Ok("audio/mpeg")
    } else {
        Err(anyhow!(
            "Supported media: PNG, GIF, JPEG, WebP, MP4, MP3, WAV and Ogg"
        ))
    }
}

pub async fn upload(db: &toasty::Db, name: String, bytes: &[u8]) -> Result<&'static str> {
    validate_name(&name)?;
    let content_type = detect_content_type(&name, bytes)?;
    let library = list(db).await?;
    ensure!(
        !library.iter().any(|media| media.name == name),
        "A media file with this name already exists"
    );
    let data = STANDARD.encode(bytes);
    let etag = compute_etag(content_type, &data);
    toasty::create!(Media {
        name,
        content_type: content_type.to_owned(),
        data,
        allow_repeats: true,
        etag,
    })
    .exec(&mut db.clone())
    .await?;
    Ok(content_type)
}

pub async fn validate_import(items: Vec<ExportedMedia>) -> Result<Vec<ExportedMedia>> {
    tokio::task::spawn_blocking(move || {
        let mut seen = HashSet::with_capacity(items.len());
        let mut validated = Vec::with_capacity(items.len());
        for item in items {
            validate_name(&item.name)?;
            ensure!(
                seen.insert(item.name.clone()),
                "Duplicate media file '{}'",
                item.name
            );
            let bytes = STANDARD.decode(&item.data).map_err(|error| {
                anyhow!("Invalid base64 data for media '{}': {error}", item.name)
            })?;
            let content_type = detect_content_type(&item.name, &bytes)
                .map_err(|error| anyhow!("Invalid media '{}': {error}", item.name))?;
            validated.push(ExportedMedia {
                name: item.name,
                content_type: content_type.to_owned(),
                data: STANDARD.encode(&bytes),
                allow_repeats: item.allow_repeats,
            });
        }
        Ok(validated)
    })
    .await?
}

pub async fn replace_all_validated(db: &toasty::Db, items: Vec<ExportedMedia>) -> Result<()> {
    let mut db = db.clone();
    let mut tx = db.transaction().await?;
    toasty::sql::statement("DELETE FROM automation_media")
        .exec(&mut tx)
        .await?;
    for item in items {
        let etag = compute_etag(&item.content_type, &item.data);
        toasty::create!(Media {
            name: item.name,
            content_type: item.content_type,
            data: item.data,
            allow_repeats: item.allow_repeats,
            etag,
        })
        .exec(&mut tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn set_allow_repeats(db: &toasty::Db, name: &str, allow: bool) -> Result<()> {
    let mut media = get(db, name).await?;
    media
        .update()
        .allow_repeats(allow)
        .exec(&mut db.clone())
        .await?;
    Ok(())
}

pub async fn delete(db: &toasty::Db, name: &str) -> Result<()> {
    validate_name(name)?;
    Media::filter(Media::fields().name().eq(name))
        .delete()
        .exec(&mut db.clone())
        .await?;
    Ok(())
}
