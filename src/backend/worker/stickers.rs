//! The sticker picker's lists and their sync with the phone.
//!
//! WhatsApp names a sticker in app-state sync by its `filehash`: the base64
//! SHA-256 of the decrypted file. ZapFast names it by the same digest in hex,
//! which is also the name of every saved or packed copy, so both sides agree
//! on which sticker a change is about.

use super::*;
use whatsapp_rust::schemas;

/// The hex content hash for a WhatsApp `filehash`. WhatsApp writes standard
/// padded base64, but an unpadded or URL-safe digest names the same file.
pub(super) fn hash_of_filehash(filehash: &str) -> Option<String> {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let filehash = filehash.trim();
    let bytes = [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|engine| engine.decode(filehash).ok())?;
    (bytes.len() == 32).then(|| bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The raw SHA-256 behind a hex content hash.
fn digest_of_hash(hash: &str) -> Option<Vec<u8>> {
    if hash.len() != 64 {
        return None;
    }
    (0..32)
        .map(|index| u8::from_str_radix(hash.get(index * 2..index * 2 + 2)?, 16).ok())
        .collect()
}

/// Whether an action carries enough to fetch the sticker from the CDN.
fn fetchable(action: &wa::sync_action_value::StickerAction) -> bool {
    action
        .direct_path
        .as_deref()
        .is_some_and(|path| !path.is_empty())
        || (action.media_key.is_none() && action.url.as_deref().is_some_and(|url| !url.is_empty()))
}

/// A download error without the CDN paths and tokens it may quote.
fn redacted(error: &str) -> String {
    use fastframe_log::redact;
    redact::words(error, |word| {
        redact::is_link(word) || word.contains("/v/") || word.contains("oh=")
    })
}

/// The WhatsApp `filehash` for a hex content hash.
pub(super) fn filehash_of_hash(hash: &str) -> Option<String> {
    use base64::Engine;
    Some(base64::engine::general_purpose::STANDARD.encode(digest_of_hash(hash)?))
}

/// How a WhatsApp sticker pack message reads in a chat.
pub(super) fn sticker_pack_content(pack: &wa::message::StickerPackMessage) -> Content {
    Content::StickerPack {
        name: pack.name.clone().unwrap_or_default(),
        publisher: pack.publisher.clone().unwrap_or_default(),
        count: pack.stickers.len() as u32,
        caption: pack
            .caption
            .clone()
            .filter(|caption| !caption.trim().is_empty()),
    }
}

/// WhatsApp accepts at most this many stickers in one pack.
const PACK_LIMIT: usize = 60;

/// Zips, uploads, and builds a sticker pack message from a pack's files.
async fn prepare_sticker_pack(
    client: &Client,
    name: String,
    publisher: String,
    files: Vec<PathBuf>,
) -> Result<Prepared, String> {
    use whatsapp_rust::sticker_pack::{
        StickerInput, StickerPackMetadata, build_sticker_pack_message, create_sticker_pack_zip,
    };
    let mut stickers = Vec::new();
    for path in files.into_iter().take(PACK_LIMIT) {
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| error.to_string())?;
        let emojis = crate::sticker_meta::emojis(&bytes);
        stickers.push((bytes, emojis));
    }
    let first = stickers
        .first()
        .ok_or("This pack has no stickers")?
        .0
        .clone();
    let (cover, thumbnail) =
        tokio::task::spawn_blocking(move || super::super::sticker_import::pack_art(&first))
            .await
            .map_err(|error| error.to_string())?
            .ok_or("Could not draw the pack's cover")?;
    let pack_id: String = rand::random::<[u8; 16]>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let inputs: Vec<StickerInput<'_>> = stickers
        .iter()
        .map(|(bytes, emojis)| StickerInput::new(bytes).with_emojis(emojis.clone()))
        .collect();
    let zip =
        create_sticker_pack_zip(&pack_id, &inputs, &cover).map_err(|error| error.to_string())?;
    // The zip and its thumbnail share one media key, so upload both together.
    let key: [u8; 32] = rand::random();
    let (zip_upload, thumbnail_upload) = tokio::try_join!(
        client.upload(
            zip.zip_bytes.clone(),
            MediaType::StickerPack,
            UploadOptions::new().with_media_key(key),
        ),
        client.upload(
            thumbnail,
            MediaType::StickerPackThumbnail,
            UploadOptions::new().with_media_key(key),
        ),
    )
    .map_err(|error| error.to_string())?;
    let metadata = StickerPackMetadata::new(pack_id, name, publisher);
    let message =
        build_sticker_pack_message(&zip, &zip_upload.into(), &thumbnail_upload.into(), metadata)
            .map_err(|error| error.to_string())?;
    let content = message
        .sticker_pack_message
        .as_option()
        .map(sticker_pack_content)
        .ok_or("Could not build the pack message")?;
    Ok(Prepared {
        message,
        content,
        thumbnail: None,
        bytes: zip.zip_bytes,
        mime: "application/zip".to_owned(),
        file_name: None,
    })
}

/// Milliseconds since the epoch, as app-state actions carry them.
fn now_millis() -> i64 {
    crate::util::now().saturating_mul(1000)
}

/// How many recent sticker messages to search for a sticker's references.
const REFERENCE_SEARCH: usize = 2000;

/// How many stickers others sent the Received shelf holds.
const RECEIVED_SHELF: usize = 200;

/// Archive marker: favorites the phone synced before ZapFast followed them
/// have been replayed.
pub(super) const FAVORITES_RECOVERED: &str = "favorite_stickers_recovered_v1";

/// The phone's "Keep chats archived" lives in RegularLow too, and syncs
/// from before ZapFast followed it consumed it, so it needs the same replay.
pub(super) const UNARCHIVE_SETTING_RECOVERED: &str = "unarchive_setting_recovered_v1";

/// A favorite sticker the phone told us about, fetched by its references.
/// The filehash is the plaintext SHA-256, which an unencrypted sticker (one
/// the phone has no media key for) needs to be fetched at all.
struct FavoriteDownload {
    action: wa::sync_action_value::StickerAction,
    file_sha256: Vec<u8>,
}

impl Downloadable for FavoriteDownload {
    fn direct_path(&self) -> Option<&str> {
        self.action
            .direct_path
            .as_deref()
            .filter(|path| !path.is_empty())
    }

    fn media_key(&self) -> Option<&[u8]> {
        self.action.media_key.as_deref()
    }

    fn file_enc_sha256(&self) -> Option<&[u8]> {
        self.action.file_enc_sha256.as_deref()
    }

    fn file_sha256(&self) -> Option<&[u8]> {
        Some(&self.file_sha256)
    }

    fn file_length(&self) -> Option<u64> {
        self.action.file_length
    }

    fn app_info(&self) -> MediaType {
        MediaType::Sticker
    }

    fn static_url(&self) -> Option<&str> {
        // Only a plain CDN file without a direct path is fetched by its URL.
        if self.media_key().is_some() || self.direct_path().is_some() {
            return None;
        }
        self.action.url.as_deref().filter(|url| !url.is_empty())
    }
}

/// A favorite change on its way to the phone.
pub(super) struct FavoritePush {
    hash: String,
    favorite: bool,
    updated_at: i64,
    /// Known CDN references, or none when the file must be uploaded first.
    action: Option<wa::sync_action_value::StickerAction>,
    /// The favorite's file, uploaded when no references are known.
    file: PathBuf,
    /// Local audio sidecar, uploaded if `action.audio` lacks complete metadata.
    audio_file: Option<PathBuf>,
    /// Re-upload both `.webp` and audio fresh instead of reusing old CDN paths.
    reupload_media: bool,
    /// Send `isFavorite=false` (`updated_at - 1`) before `isFavorite=true`
    /// (`updated_at`) so phones replace an existing silent favorite cleanly.
    replace_on_phone: bool,
}

/// Whether a sticker's embedded audio message carries CDN download references.
fn audio_fetchable(audio: &wa::message::AudioMessage) -> bool {
    audio
        .direct_path
        .as_deref()
        .is_some_and(|path| !path.is_empty())
        || (audio.media_key.is_none() && audio.url.as_deref().is_some_and(|url| !url.is_empty()))
}

/// Whether an embedded audio submessage satisfies WhatsApp's `StickerAudio`
/// completeness check (`isCompleteStickerAudio`), including keys, lengths,
/// and playback duration.
fn audio_complete(audio: &wa::message::AudioMessage) -> bool {
    audio_fetchable(audio)
        && audio.seconds.is_some_and(|seconds| seconds > 0)
        && audio
            .media_key
            .as_deref()
            .is_some_and(|key| !key.is_empty())
        && audio
            .file_sha256
            .as_deref()
            .is_some_and(|digest| !digest.is_empty())
        && audio
            .file_enc_sha256
            .as_deref()
            .is_some_and(|digest| !digest.is_empty())
        && audio.file_length.is_some_and(|length| length > 0)
}

/// File extension matching an audio MIME type for sidecar storage.
fn audio_ext_for_mime(mime: Option<&str>) -> &'static str {
    let base = mime
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/aac" => "aac",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        _ => "ogg",
    }
}

/// Copies the 10 wire fields shared by WhatsApp's `StickerAudio` submessage so
/// `StickerAction.audio` and `StickerMetadata.audio` only carry expected keys.
pub(super) fn sticker_audio_for_sync(
    audio: &wa::message::AudioMessage,
) -> wa::message::AudioMessage {
    let mut out = wa::message::AudioMessage::default();
    out.url = audio.url.clone();
    out.mimetype = audio.mimetype.clone();
    out.file_sha256 = audio.file_sha256.clone();
    out.file_length = audio.file_length;
    out.seconds = audio.seconds;
    out.media_key = audio.media_key.clone();
    out.file_enc_sha256 = audio.file_enc_sha256.clone();
    out.direct_path = audio.direct_path.clone();
    out.media_key_timestamp = audio.media_key_timestamp;
    out.waveform = audio.waveform.clone();
    out
}

/// References from a sticker message, as a favorite action carries them.
fn action_of_message(
    sticker: &wa::message::StickerMessage,
    audio: Option<&wa::message::AudioMessage>,
) -> wa::sync_action_value::StickerAction {
    let mut proto = wa::sync_action_value::StickerAction::default();
    proto.url = sticker.url.clone();
    proto.file_enc_sha256 = sticker.file_enc_sha256.clone();
    proto.media_key = sticker.media_key.clone();
    proto.mimetype = sticker.mimetype.clone();
    proto.height = sticker.height;
    proto.width = sticker.width;
    proto.direct_path = sticker.direct_path.clone();
    proto.file_length = sticker.file_length;
    proto.is_lottie = sticker.is_lottie;
    proto.is_avatar_sticker = sticker.is_avatar;
    if let Some(audio) = audio.filter(|audio| audio_fetchable(audio)) {
        proto.audio = MessageField::some(sticker_audio_for_sync(audio));
    }
    proto
}

/// References from the phone's recent-sticker list.
fn action_of_metadata(sticker: &wa::StickerMetadata) -> wa::sync_action_value::StickerAction {
    let mut proto = wa::sync_action_value::StickerAction::default();
    proto.url = sticker.url.clone();
    proto.file_enc_sha256 = sticker.file_enc_sha256.clone();
    proto.media_key = sticker.media_key.clone();
    proto.mimetype = sticker.mimetype.clone();
    proto.height = sticker.height;
    proto.width = sticker.width;
    proto.direct_path = sticker.direct_path.clone();
    proto.file_length = sticker.file_length;
    proto.is_lottie = sticker.is_lottie;
    proto.image_hash = sticker.image_hash.clone();
    proto.is_avatar_sticker = sticker.is_avatar_sticker;
    if let Some(audio) = sticker.audio.as_option().filter(|audio| audio_fetchable(audio)) {
        proto.audio = MessageField::some(sticker_audio_for_sync(audio));
    }
    proto
}

/// Tells the phone about one favorite change, uploading the sticker (and any
/// local audio sidecar) first when the phone could not fetch it otherwise or
/// when an audio sticker repair requests fresh CDN media. Returns the
/// references sent.
async fn push_favorite(client: &Client, push: FavoritePush) -> Result<Vec<u8>, String> {
    let filehash = filehash_of_hash(&push.hash).ok_or("not a sticker hash")?;
    let mut action = push.action.unwrap_or_default();
    if push.favorite && (push.reupload_media || action.direct_path.is_none()) {
        let bytes = tokio::fs::read(&push.file)
            .await
            .map_err(|error| error.to_string())?;
        let size = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()
            .and_then(|reader| reader.into_dimensions().ok());
        let upload = client
            .upload(bytes, MediaType::Sticker, UploadOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        let preserved_lottie = action.is_lottie;
        let preserved_image_hash = action.image_hash;
        let preserved_avatar = action.is_avatar_sticker;
        let preserved_audio = if push.reupload_media {
            MessageField::none()
        } else {
            action.audio
        };
        action = {
            let mut proto = wa::sync_action_value::StickerAction::default();
            proto.url = Some(upload.url);
            proto.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
            proto.media_key = Some(upload.media_key.to_vec());
            proto.mimetype = Some("image/webp".to_owned());
            proto.width = size.map(|(width, _)| width);
            proto.height = size.map(|(_, height)| height);
            proto.direct_path = Some(upload.direct_path);
            proto.file_length = Some(upload.file_length);
            proto.is_lottie = preserved_lottie;
            proto.image_hash = preserved_image_hash;
            proto.is_avatar_sticker = preserved_avatar;
            proto.audio = preserved_audio;
            proto
        };
    }
    if push.favorite
        && (push.reupload_media || !action.audio.as_option().is_some_and(audio_complete))
        && let Some(audio_path) = push.audio_file
        && let Ok(audio_bytes) = tokio::fs::read(&audio_path).await
        && !audio_bytes.is_empty()
    {
        let (seconds, waveform) = tokio::task::spawn_blocking({
            let audio_bytes = audio_bytes.clone();
            move || super::sticker_audio_metrics(&audio_bytes)
        })
        .await
        .map_err(|error| error.to_string())?;
        let mime = sticker_audio_mime_for_path(&audio_path);
        let audio_upload = client
            .upload(audio_bytes, MediaType::Audio, UploadOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        let mut audio_proto = wa::message::AudioMessage::default();
        audio_proto.url = Some(audio_upload.url);
        audio_proto.mimetype = Some(mime.to_owned());
        audio_proto.file_sha256 = Some(audio_upload.file_sha256.to_vec());
        audio_proto.file_length = Some(audio_upload.file_length);
        audio_proto.seconds = Some(seconds);
        audio_proto.media_key = Some(audio_upload.media_key.to_vec());
        audio_proto.file_enc_sha256 = Some(audio_upload.file_enc_sha256.to_vec());
        audio_proto.direct_path = Some(audio_upload.direct_path);
        audio_proto.media_key_timestamp = Some(audio_upload.media_key_timestamp);
        audio_proto.waveform = waveform;
        action.audio = MessageField::some(audio_proto);
    }
    if push.favorite && push.replace_on_phone {
        let mut unfav_action = wa::sync_action_value::StickerAction::default();
        unfav_action.is_favorite = Some(false);
        let unfav_value = {
            let mut proto = wa::SyncActionValue::default();
            proto.sticker_action = MessageField::some(unfav_action);
            proto.timestamp = Some(push.updated_at.saturating_sub(1));
            proto
        };
        if let Err(error) = client
            .send_app_state_action(&schemas::FAVORITE_STICKER, &[&filehash], &unfav_value)
            .await
        {
            log::warn!("unfavorite step before audio sticker replacement failed: {error}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    }
    action.is_favorite = Some(push.favorite);
    let encoded = action.encode_to_vec();
    let value = {
        let mut proto = wa::SyncActionValue::default();
        proto.sticker_action = MessageField::some(action);
        proto.timestamp = Some(push.updated_at);
        proto
    };
    client
        .send_app_state_action(&schemas::FAVORITE_STICKER, &[&filehash], &value)
        .await
        .map_err(|error| error.to_string())?;
    Ok(encoded)
}

/// A chat sticker's content hash, so copies from different messages count
/// once, or its path when the message carries no hash.
fn archived_hash(sticker: &crate::archive::ArchivedSticker) -> String {
    sticker
        .raw
        .as_deref()
        .and_then(|raw| wa::Message::decode_from_slice(raw).ok())
        .and_then(|message| {
            let base = unwrapped_base(message.get_base_message());
            let sticker = sticker_of(base)?;
            sticker_hash(
                sticker.file_sha256.as_deref(),
                sticker.file_enc_sha256.as_deref(),
            )
        })
        .unwrap_or_else(|| sticker.path.display().to_string())
}

impl Worker {
    /// Sends the picker its lists: saved stickers, packs, Recent, which holds
    /// the phone's recent stickers and the ones we sent, newest first, minus
    /// those removed from Recent since their last use, and Received, the
    /// stickers others sent that are neither in Recent nor in Favorites.
    pub(super) fn emit_stickers(&mut self) {
        let removed = self.archive.removed_recent_stickers().unwrap_or_default();
        let hidden = |hash: &str, used: i64| removed.get(hash).is_some_and(|at| *at >= used);
        let mut seen = HashSet::new();
        let mut list: Vec<(i64, PathBuf, String)> = Vec::new();
        if let Ok(phone) = self.archive.phone_stickers() {
            for sticker in phone {
                if let Some(path) = sticker.path
                    && path.exists()
                    && !hidden(&sticker.hash, sticker.last_used)
                    && seen.insert(sticker.hash.clone())
                {
                    list.push((sticker.last_used, path, sticker.hash));
                }
            }
        }
        match self.archive.recent_stickers(80, true) {
            Ok(rows) => {
                for sticker in rows {
                    let hash = archived_hash(&sticker);
                    if !hidden(&hash, sticker.last_used) && seen.insert(hash.clone()) {
                        list.push((sticker.last_used, sticker.path, hash));
                    }
                }
            }
            Err(error) => log::warn!("could not list stickers: {error}"),
        }
        list.sort_by_key(|(when, _, _)| std::cmp::Reverse(*when));
        self.recent_hashes = list
            .iter()
            .map(|(_, path, hash)| (path.clone(), hash.clone()))
            .collect();
        let favorites = self.saved_stickers();
        let packs = self.sticker_packs();
        let recent: Vec<PathBuf> = list.into_iter().map(|(_, path, _)| path).collect();
        // Favorites are named after their content hash.
        seen.extend(
            favorites
                .iter()
                .filter_map(|path| Some(path.file_stem()?.to_string_lossy().into_owned())),
        );
        // Lock state is unreliable until the authenticated replay completes.
        let received: Vec<PathBuf> = if !self.privacy_ready {
            Vec::new()
        } else {
            // ponytail: a fixed 4x headroom for duplicates and exclusions; page
            // the query if an archive ever repeats more than that.
            match self.archive.recent_stickers(RECEIVED_SHELF * 4, false) {
                Ok(rows) => rows
                    .into_iter()
                    .filter(|sticker| seen.insert(archived_hash(sticker)))
                    .map(|sticker| sticker.path)
                    .take(RECEIVED_SHELF)
                    .collect(),
                Err(error) => {
                    log::warn!("could not list received stickers: {error}");
                    Vec::new()
                }
            }
        };
        let listed: Vec<PathBuf> = favorites
            .iter()
            .chain(&recent)
            .chain(&received)
            .chain(packs.iter().flat_map(|pack| &pack.stickers))
            .cloned()
            .collect();
        let emojis = self.sticker_emojis(&listed);
        let audio = self.sticker_audio_map(&listed);
        self.emit(Event::Stickers {
            favorites,
            packs,
            recent,
            received,
            emojis,
            audio,
        });
    }

    /// Maps listed picker sticker paths to their audio preview source, checking
    /// saved sidecars first and then archived audio-sticker messages.
    pub(super) fn sticker_audio_map(
        &self,
        paths: &[PathBuf],
    ) -> HashMap<PathBuf, crate::model::StickerAudio> {
        use crate::model::StickerAudio;

        if paths.is_empty() {
            return HashMap::new();
        }
        let archived = self.archive.audio_stickers().unwrap_or_default();
        let mut by_path: HashMap<PathBuf, StickerAudio> = HashMap::new();
        let mut by_hash: HashMap<String, StickerAudio> = HashMap::new();
        let prefer = |slot: &mut Option<StickerAudio>, next: StickerAudio| match (&*slot, &next) {
            (None, _) | (Some(StickerAudio::Downloadable { .. }), StickerAudio::Ready(_)) => {
                *slot = Some(next);
            }
            _ => {}
        };
        for row in archived {
            let entry = match row.audio_path.filter(|path| path.exists()) {
                Some(audio_path) => StickerAudio::Ready(audio_path),
                None => StickerAudio::Downloadable {
                    chat: row.chat,
                    message: row.id,
                },
            };
            if let Some(sticker_path) = row.sticker_path {
                if let Ok(bytes) = std::fs::read(&sticker_path) {
                    let hash = super::super::sticker_store::content_hash(&bytes);
                    let mut slot = by_hash.get(&hash).cloned();
                    prefer(&mut slot, entry.clone());
                    if let Some(chosen) = slot {
                        by_hash.insert(hash, chosen);
                    }
                }
                let mut slot = by_path.get(&sticker_path).cloned();
                prefer(&mut slot, entry);
                if let Some(chosen) = slot {
                    by_path.insert(sticker_path, chosen);
                }
            }
        }

        let mut found = HashMap::new();
        for path in paths {
            if let Some(sidecar) = super::super::sticker_store::audio_sidecar(path) {
                found.insert(path.clone(), StickerAudio::Ready(sidecar));
                continue;
            }
            if let Some(entry) = by_path.get(path) {
                found.insert(path.clone(), entry.clone());
                continue;
            }
            let hash = self
                .recent_hashes
                .get(path)
                .cloned()
                .or_else(|| {
                    let stem = path.file_stem()?.to_str()?;
                    (stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| stem.to_owned())
                })
                .or_else(|| {
                    std::fs::read(path)
                        .ok()
                        .map(|bytes| super::super::sticker_store::content_hash(&bytes))
                });
            if let Some(hash) = hash
                && let Some(entry) = by_hash.get(&hash)
            {
                found.insert(path.clone(), entry.clone());
            }
        }
        found
    }

    /// The emojis each sticker file is tagged with, read from its metadata
    /// once per file version.
    fn sticker_emojis(&mut self, paths: &[PathBuf]) -> HashMap<PathBuf, Vec<String>> {
        let mut found = HashMap::new();
        for path in paths {
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            let stamp = (metadata.len(), metadata.modified().ok());
            let emojis = match self.emoji_cache.get(path) {
                Some((seen, emojis)) if *seen == stamp => emojis.clone(),
                _ => {
                    let emojis = std::fs::read(path)
                        .map(|bytes| crate::sticker_meta::emojis(&bytes))
                        .unwrap_or_default();
                    self.emoji_cache
                        .insert(path.clone(), (stamp, emojis.clone()));
                    emojis
                }
            };
            if !emojis.is_empty() {
                found.insert(path.clone(), emojis);
            }
        }
        found
    }

    /// Takes a sticker out of Recent here and on the phone.
    pub(super) fn remove_recent_sticker(&mut self, path: &Path) {
        let Some(hash) = self.recent_hashes.get(path).cloned() else {
            return;
        };
        let now = crate::util::now();
        if let Err(error) = self.archive.remove_recent_sticker(&hash, now) {
            log::warn!("could not remove a recent sticker: {error}");
        }
        self.emit_stickers();
        let (Some(client), Some(filehash)) = (self.client.clone(), filehash_of_hash(&hash)) else {
            return;
        };
        tokio::spawn(async move {
            let value = {
                let mut proto = wa::SyncActionValue::default();
                proto.remove_recent_sticker_action = MessageField::some({
                    let mut proto = wa::sync_action_value::RemoveRecentStickerAction::default();
                    proto.last_sticker_sent_ts = Some(now_millis());
                    proto
                });
                proto.timestamp = Some(now_millis());
                proto
            };
            if let Err(error) = client
                .send_app_state_action(&schemas::REMOVE_RECENT_STICKER, &[&filehash], &value)
                .await
            {
                log::warn!("could not remove a recent sticker on the phone: {error}");
            }
        });
    }

    /// Looks up downloadable audio track references for a favorite sticker
    /// across synced favorite actions, archived chat messages, and phone recents.
    fn favorite_audio_source(&self, hash: &str) -> Option<wa::message::AudioMessage> {
        if let Ok(Some(state)) = self.archive.favorite_sticker(hash)
            && let Some(raw) = state.action.as_deref()
            && let Ok(action) = wa::sync_action_value::StickerAction::decode_from_slice(raw)
            && let Some(audio) = action.audio.as_option().filter(|audio| audio_fetchable(audio))
        {
            return Some(sticker_audio_for_sync(audio));
        }
        if let Some(action) = self.sticker_references(hash)
            && let Some(audio) = action.audio.as_option().filter(|audio| audio_fetchable(audio))
        {
            return Some(sticker_audio_for_sync(audio));
        }
        if let Ok(phone) = self.archive.phone_stickers()
            && let Some(sticker) = phone.into_iter().find(|sticker| sticker.hash == hash)
            && let Ok(meta) = wa::StickerMetadata::decode_from_slice(&sticker.raw)
            && let Some(audio) = meta.audio.as_option().filter(|audio| audio_fetchable(audio))
        {
            return Some(sticker_audio_for_sync(audio));
        }
        None
    }

    /// Ensures a favorite sticker's audio sidecar is preserved next to
    /// `{hash}.webp` when the sticker carries audio on WhatsApp, copying an
    /// already-cached track or downloading it directly to the sidecar store.
    fn sync_favorite_audio_sidecar(&mut self, hash: &str, hint_path: Option<&Path>) {
        let saved_dir = self.dirs.saved_sticker_dir();
        let saved_path = saved_dir.join(format!("{hash}.webp"));
        if super::super::sticker_store::audio_sidecar(&saved_path).is_some() {
            return;
        }
        let mut lookup = Vec::with_capacity(2);
        if let Some(hint) = hint_path {
            lookup.push(hint.to_path_buf());
        }
        if lookup.first().is_none_or(|first| *first != saved_path) {
            lookup.push(saved_path);
        }
        let mut map = self.sticker_audio_map(&lookup);
        if let Some(crate::model::StickerAudio::Ready(audio_path)) =
            lookup.iter().find_map(|path| map.remove(path))
        {
            if super::super::sticker_store::save_audio_sidecar(&saved_dir, hash, &audio_path)
                .is_some()
            {
                self.emit_stickers();
            }
            return;
        }
        let Some(audio) = self.favorite_audio_source(hash) else {
            return;
        };
        if attachment_is_too_large(audio.file_length) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        if !self.favorite_audio_fetches.insert(hash.to_owned()) {
            return;
        }
        let ext = audio_ext_for_mime(audio.mimetype.as_deref());
        let cache_dir = self.dirs.media_cache_dir();
        let target = cache_dir.join(format!("fav-audio-{hash}.{ext}"));
        let commands = self.commands.clone();
        let hash = hash.to_owned();
        tokio::spawn(async move {
            let deadline = attachment_deadline(audio.file_length);
            let result = with_attachment_deadline(deadline, async {
                match download_attachment(&client, &audio, &cache_dir, &target, ATTACHMENT_DOWNLOAD_LIMIT)
                    .await
                {
                    Ok(path) => Ok(path),
                    Err(error) => {
                        if ["401", "403", "404", "410"]
                            .iter()
                            .any(|code| error.contains(code))
                        {
                            let _ = client.refresh_media_conn(true).await;
                            download_attachment(
                                &client,
                                &audio,
                                &cache_dir,
                                &target,
                                ATTACHMENT_DOWNLOAD_LIMIT,
                            )
                            .await
                        } else {
                            Err(error)
                        }
                    }
                }
            })
            .await;
            let _ = commands.send(Command::FavoriteAudioFetched { hash, result });
        });
    }

    /// Saves a downloaded audio sidecar for a favorite sticker and schedules
    /// a push if its synced `StickerAction` did not already include audio.
    pub(super) fn favorite_audio_fetched(&mut self, hash: &str, result: Result<PathBuf, String>) {
        self.favorite_audio_fetches.remove(hash);
        match result {
            Ok(path) => {
                let dir = self.dirs.saved_sticker_dir();
                let saved =
                    super::super::sticker_store::save_audio_sidecar(&dir, hash, &path).is_some();
                let _ = std::fs::remove_file(&path);
                if saved {
                    log::info!("saved audio sidecar for favorite sticker");
                    self.emit_stickers();
                    let needs_push = self
                        .archive
                        .favorite_sticker(hash)
                        .ok()
                        .flatten()
                        .is_some_and(|state| {
                            state.favorite
                                && !state
                                    .action
                                    .as_deref()
                                    .and_then(|raw| {
                                        wa::sync_action_value::StickerAction::decode_from_slice(raw)
                                            .ok()
                                    })
                                    .is_some_and(|act| {
                                        act.audio.as_option().is_some_and(audio_fetchable)
                                    })
                        });
                    if needs_push {
                        self.repair_audio_favorites(false);
                        self.push_favorites();
                    }
                }
            }
            Err(error) => log::warn!(
                "could not fetch favorite sticker audio: {}",
                redacted(&error)
            ),
        }
    }

    /// Makes a sticker a favorite here and on the phone.
    pub(super) fn favorite_sticker(&mut self, path: &Path) {
        let dir = self.dirs.saved_sticker_dir();
        let hash = match super::super::sticker_store::save(&dir, path) {
            Ok(hash) => hash,
            Err(error) => {
                self.emit(Event::Error(format!("Could not add to favorites: {error}")));
                return;
            }
        };
        self.sync_favorite_audio_sidecar(&hash, Some(path));
        self.favorite_changed_here(hash, true);
    }

    /// Removes a favorite here and on the phone.
    pub(super) fn unfavorite_sticker(&mut self, path: &Path) {
        // Restrict deletion to files in the favorites directory.
        if !path.starts_with(self.dirs.saved_sticker_dir()) {
            return;
        }
        let hash = std::fs::read(path)
            .ok()
            .map(|bytes| super::super::sticker_store::content_hash(&bytes));
        if std::fs::remove_file(path).is_err() {
            return;
        }
        super::super::sticker_store::remove_audio_sidecars(path);
        match hash {
            Some(hash) => self.favorite_changed_here(hash, false),
            None => self.emit_stickers(),
        }
    }

    fn favorite_changed_here(&mut self, hash: String, favorite: bool) {
        let now = now_millis();
        if let Err(error) = self
            .archive
            .set_favorite_sticker(&hash, favorite, now, None, false)
        {
            log::warn!("could not record a favorite sticker: {error}");
        }
        self.emit_stickers();
        self.push_favorites();
    }

    /// Sends every favorite change the phone has not seen, one at a time.
    /// Favorites saved before sync existed, or while offline, count too, so
    /// they reach the phone once after linking.
    pub(super) fn push_favorites(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if self.favorites_pushing {
            self.favorites_again = true;
            return;
        }
        let dir = self.dirs.saved_sticker_dir();
        // Saved files the sync table has never seen are favorites to send.
        for path in super::super::sticker_store::saved(&dir) {
            let Some(hash) = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
            else {
                continue;
            };
            if filehash_of_hash(&hash).is_some()
                && matches!(self.archive.favorite_sticker(&hash), Ok(None))
            {
                let when = std::fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or_else(now_millis, |age| age.as_millis() as i64);
                let _ = self
                    .archive
                    .set_favorite_sticker(&hash, true, when, None, false);
            }
        }
        let waiting = match self.archive.unpushed_favorite_stickers() {
            Ok(waiting) => waiting,
            Err(error) => {
                log::warn!("could not list favorite stickers to sync: {error}");
                return;
            }
        };
        if waiting.is_empty() {
            return;
        }
        let pushes: Vec<FavoritePush> = waiting
            .into_iter()
            .map(|(hash, state)| {
                let mut action = state
                    .action
                    .and_then(|raw| {
                        wa::sync_action_value::StickerAction::decode_from_slice(&raw).ok()
                    })
                    .or_else(|| self.sticker_references(&hash));
                if let Some(ref mut act) = action
                    && !act.audio.as_option().is_some_and(audio_complete)
                    && let Some(refs) = self.sticker_references(&hash)
                    && refs.audio.as_option().is_some_and(audio_complete)
                {
                    act.audio = refs.audio;
                }
                let file = dir.join(format!("{hash}.webp"));
                let audio_file = state
                    .favorite
                    .then(|| super::super::sticker_store::audio_sidecar(&file))
                    .flatten();
                let has_audio = state.favorite && audio_file.is_some();
                let needs_audio_repair = has_audio
                    && (self.audio_repush.contains(&hash)
                        || !action
                            .as_ref()
                            .is_some_and(|act| act.audio.as_option().is_some_and(audio_complete)));
                FavoritePush {
                    file,
                    audio_file,
                    hash,
                    favorite: state.favorite,
                    updated_at: state.updated_at,
                    action,
                    reupload_media: needs_audio_repair,
                    replace_on_phone: needs_audio_repair,
                }
            })
            .collect();
        for push in &pushes {
            if push.favorite && push.replace_on_phone {
                self.audio_replace_echoes
                    .insert(push.hash.clone(), push.updated_at.saturating_sub(1));
            }
        }
        self.push_batch_ok = 0;
        self.push_batch_failed = 0;
        self.push_batch_audio = 0;
        self.favorites_pushing = true;
        let commands = self.commands.clone();
        tokio::spawn(async move {
            for push in pushes {
                let (hash, updated_at) = (push.hash.clone(), push.updated_at);
                let result = push_favorite(&client, push).await;
                let _ = commands.send(Command::FavoritePushed {
                    hash,
                    updated_at,
                    result,
                });
            }
            let _ = commands.send(Command::FavoritesPushed);
        });
    }

    /// CDN references for a sticker we have seen in a chat or on the phone's
    /// recent list, so a favorite need not be uploaded again.
    ///
    /// Chat messages are searched first (and messages carrying audio preferred),
    /// unwrapping `audio_sticker_message` and `lottie_sticker_message` envelopes
    /// so original server CDN references are preserved on favorite sync.
    fn sticker_references(&self, hash: &str) -> Option<wa::sync_action_value::StickerAction> {
        if let Ok(raws) = self.archive.sticker_message_raws(REFERENCE_SEARCH) {
            let mut fallback = None;
            for raw in raws {
                let Ok(message) = wa::Message::decode_from_slice(&raw) else {
                    continue;
                };
                let base = unwrapped_base(message.get_base_message());
                let Some(sticker) = sticker_of(base) else {
                    continue;
                };
                let matches =
                    sticker_hash(sticker.file_sha256.as_deref(), None).as_deref() == Some(hash);
                if matches && sticker.direct_path.is_some() {
                    let audio = sticker_audio_of(base);
                    let action = action_of_message(sticker, audio);
                    if audio.is_some() {
                        return Some(action);
                    }
                    if fallback.is_none() {
                        fallback = Some(action);
                    }
                }
            }
            if let Some(action) = fallback {
                return Some(action);
            }
        }
        if let Ok(phone) = self.archive.phone_stickers()
            && let Some(sticker) = phone.into_iter().find(|sticker| sticker.hash == hash)
            && let Ok(meta) = wa::StickerMetadata::decode_from_slice(&sticker.raw)
            && meta.direct_path.is_some()
        {
            return Some(action_of_metadata(&meta));
        }
        None
    }

    /// Records the phone's copy of a favorite change.
    pub(super) fn favorite_pushed(
        &mut self,
        hash: &str,
        updated_at: i64,
        result: Result<Vec<u8>, String>,
    ) {
        match result {
            Ok(action) => {
                self.audio_repush.remove(hash);
                self.push_batch_ok += 1;
                if wa::sync_action_value::StickerAction::decode_from_slice(&action)
                    .ok()
                    .is_some_and(|act| act.audio.as_option().is_some_and(audio_complete))
                {
                    self.push_batch_audio += 1;
                }
                let _ = self
                    .archive
                    .favorite_sticker_pushed(hash, updated_at, Some(&action));
            }
            // Left unpushed, so the next connection tries again.
            Err(error) => {
                self.push_batch_failed += 1;
                log::warn!("could not sync a favorite sticker: {error}");
            }
        }
    }

    /// The push task finished; start another if changes arrived meanwhile, or
    /// finish any pending manual cross-device sync.
    pub(super) fn favorites_pushed(&mut self) {
        self.favorites_pushing = false;
        log::info!(
            "favorite sticker sync batch finished: ok={}, with_audio={}, failed={}",
            self.push_batch_ok,
            self.push_batch_audio,
            self.push_batch_failed
        );
        if std::mem::take(&mut self.favorites_again) {
            self.push_favorites();
            if self.favorites_pushing {
                return;
            }
        }
        if std::mem::take(&mut self.manual_sync_pending) {
            self.stickers_syncing = false;
            self.emit(Event::StickersSynced {
                complete: self.push_batch_failed == 0,
            });
        }
    }

    /// Applies a favorite added or removed on the phone. The phone's change
    /// comes later in the sync order than anything it already had from us, so
    /// it wins unless a change made here is still on its way to the phone and
    /// is newer. A new favorite is copied from a local copy of the same sticker
    /// or fetched into the favorites folder, and fetched again on the next
    /// connection until its file arrives.
    pub(super) fn favorite_sticker_update(&mut self, update: &wa_events::FavoriteStickerUpdate) {
        let source = if update.from_full_sync {
            "phone (full sync)"
        } else {
            "phone"
        };
        let Some(hash) = hash_of_filehash(&update.filehash) else {
            log::warn!(
                "ignored a favorite sticker change from the {source}: unreadable file hash ({} characters)",
                update.filehash.len()
            );
            return;
        };
        let Some(favorite) = update.action.is_favorite else {
            log::warn!("ignored a favorite sticker change from the {source}: no favorite flag");
            return;
        };
        // Syncd timestamps are milliseconds; a missing one reads as the epoch.
        let stamped = update.timestamp.timestamp_millis();
        if !favorite
            && self
                .audio_replace_echoes
                .get(&hash)
                .is_some_and(|&echo_ts| stamped == echo_ts)
        {
            self.audio_replace_echoes.remove(&hash);
            log::info!("ignored self-echo from audio sticker replacement on the {source}");
            return;
        }
        if let Ok(Some(known)) = self.archive.favorite_sticker(&hash)
            && !known.pushed
            && known.updated_at > stamped
        {
            log::info!("kept a newer favorite sticker change made here over one from the {source}");
            return;
        }
        let at = if stamped > 0 { stamped } else { now_millis() };
        // Removing a favorite carries no references; keep the ones we know.
        let action = fetchable(&update.action).then(|| update.action.encode_to_vec());
        if let Err(error) =
            self.archive
                .set_favorite_sticker(&hash, favorite, at, action.as_deref(), true)
        {
            log::warn!("could not record a favorite sticker: {error}");
        }
        log::info!(
            "favorite sticker {} on the {source}",
            if favorite { "added" } else { "removed" }
        );
        if !favorite {
            let path = self.dirs.saved_sticker_dir().join(format!("{hash}.webp"));
            super::super::sticker_store::remove_audio_sidecars(&path);
            if std::fs::remove_file(&path).is_ok() {
                self.emit_stickers();
            }
            return;
        }
        // Through the queue: a snapshot of the phone's favorites replays
        // every one of them here at once.
        let saved = self.dirs.saved_sticker_dir().join(format!("{hash}.webp"));
        if saved.exists() {
            self.sync_favorite_audio_sidecar(&hash, None);
        } else if !self.copy_local_favorite(&hash) {
            self.sticker_pace.push(hash);
            self.pump_favorite_stickers();
        }
    }

    /// Scans local saved favorites to pull missing audio sidecars and re-queue
    /// audio favorites whose synced `StickerAction` omitted `audio` (`field 14`)
    /// so WhatsApp on the phone receives their audio without re-sending them.
    pub(super) fn repair_audio_favorites(&mut self, force_repush: bool) -> usize {
        let dir = self.dirs.saved_sticker_dir();
        let mut queued = 0usize;
        for path in super::super::sticker_store::saved(&dir) {
            let Some(hash) = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
            else {
                continue;
            };
            if filehash_of_hash(&hash).is_none() {
                continue;
            }
            if super::super::sticker_store::audio_sidecar(&path).is_none() {
                self.sync_favorite_audio_sidecar(&hash, Some(&path));
            }
            let has_audio = super::super::sticker_store::audio_sidecar(&path).is_some();
            match self.archive.favorite_sticker(&hash) {
                Ok(None) if has_audio || force_repush => {
                    let when = std::fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or_else(now_millis, |age| age.as_millis() as i64);
                    if self
                        .archive
                        .set_favorite_sticker(&hash, true, when, None, false)
                        .is_ok()
                    {
                        if has_audio {
                            self.audio_repush.insert(hash);
                        }
                        queued += 1;
                    }
                }
                Ok(Some(state)) if state.favorite => {
                    let action = state.action.as_deref().and_then(|raw| {
                        wa::sync_action_value::StickerAction::decode_from_slice(raw).ok()
                    });
                    let missing_audio = has_audio
                        && !action
                            .as_ref()
                            .is_some_and(|act| act.audio.as_option().is_some_and(audio_complete));
                    if missing_audio || force_repush {
                        if state.pushed || force_repush || missing_audio {
                            let next_at = now_millis().max(state.updated_at.saturating_add(2));
                            if self
                                .archive
                                .set_favorite_sticker(&hash, true, next_at, None, false)
                                .is_ok()
                            {
                                if has_audio {
                                    self.audio_repush.insert(hash);
                                }
                                queued += 1;
                            }
                        } else {
                            queued += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        if queued > 0 {
            log::info!("queued {queued} favorite stickers for audio/cross-device repair sync");
        }
        queued
    }

    /// Manually resyncs app-state favorites with the phone and repairs/pushes
    /// local audio stickers across devices.
    pub(super) fn sync_stickers_across_devices(&mut self) {
        if self.stickers_syncing {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.emit(Event::StickersSyncing(false));
            self.emit(Event::Error(
                "Connect to WhatsApp to sync stickers".to_owned(),
            ));
            return;
        };
        self.stickers_syncing = true;
        self.emit(Event::StickersSyncing(true));
        let commands = self.commands.clone();
        tokio::spawn(async move {
            use whatsapp_rust::{AppStateResyncMode, WAPatchName};
            let complete = match client
                .resync_app_state(vec![WAPatchName::RegularLow], AppStateResyncMode::Snapshot)
                .await
            {
                Ok(report) => report.synced.contains(&WAPatchName::RegularLow),
                Err(error) => {
                    log::warn!("manual sticker resync failed: {error}");
                    false
                }
            };
            let _ = commands.send(Command::StickersSynced { complete });
        });
    }

    /// Finishes a manual cross-device sticker sync after the app-state
    /// snapshot returns, waiting for queued favorite uploads before reporting
    /// completion.
    pub(super) fn stickers_synced(&mut self, complete: bool) {
        self.repair_audio_favorites(complete);
        self.push_favorites();
        self.fetch_missing_favorites();
        self.emit_stickers();
        if complete && self.favorites_pushing {
            self.manual_sync_pending = true;
            self.stickers_syncing = true;
        } else {
            self.stickers_syncing = false;
            self.manual_sync_pending = false;
            self.emit(Event::StickersSynced { complete });
        }
    }

    /// Brings a favorite's file into the favorites folder: from a copy of the
    /// same sticker already on this computer, otherwise from the CDN.
    fn fetch_favorite(&mut self, hash: String) {
        let dir = self.dirs.saved_sticker_dir();
        let path = dir.join(format!("{hash}.webp"));
        if path.exists() || self.favorite_fetches.contains(&hash) || self.copy_local_favorite(&hash)
        {
            return;
        }
        let Some(file_sha256) = digest_of_hash(&hash) else {
            return;
        };
        let stored = self
            .archive
            .favorite_sticker(&hash)
            .ok()
            .flatten()
            .and_then(|known| known.action)
            .and_then(|raw| wa::sync_action_value::StickerAction::decode_from_slice(&raw).ok());
        let candidates: Vec<FavoriteDownload> = stored
            .into_iter()
            .chain(self.sticker_references(&hash))
            .filter(fetchable)
            .map(|action| FavoriteDownload {
                action,
                file_sha256: file_sha256.clone(),
            })
            .collect();
        if candidates.is_empty() {
            log::warn!(
                "could not fetch a favorite sticker: no download references and no local copy"
            );
            return;
        }
        let Some(client) = self.client.clone() else {
            log::info!("a favorite sticker will be fetched once connected");
            return;
        };
        self.favorite_fetches.insert(hash.clone());
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let mut result = Err("no download references".to_owned());
            for download in &candidates {
                result =
                    download_attachment(&client, download, &dir, &path, ATTACHMENT_DOWNLOAD_LIMIT)
                        .await;
                if result.is_ok() {
                    break;
                }
            }
            let _ = commands.send(Command::FavoriteFetched { hash, result });
        });
    }

    /// Saves a favorite from a copy of the same sticker already on this
    /// computer, which costs the servers nothing. Whether it did.
    fn copy_local_favorite(&mut self, hash: &str) -> bool {
        let Some(source) = self.local_sticker_copy(hash) else {
            return false;
        };
        match super::super::sticker_store::save(&self.dirs.saved_sticker_dir(), &source) {
            Ok(_) => {
                log::info!("favorite sticker copied from a local copy");
                self.sync_favorite_audio_sidecar(hash, Some(&source));
                self.emit_stickers();
                true
            }
            Err(error) => {
                log::warn!("could not copy a favorite sticker: {error}");
                false
            }
        }
    }

    /// A file on this computer holding the sticker with this content hash: in
    /// the phone's recent stickers, stickers from chats, or a pack.
    fn local_sticker_copy(&self, hash: &str) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(phone) = self.archive.phone_stickers() {
            candidates.extend(
                phone
                    .into_iter()
                    .filter(|sticker| sticker.hash == hash)
                    .filter_map(|sticker| sticker.path),
            );
        }
        if let Ok(rows) = self.archive.recent_stickers(REFERENCE_SEARCH, true) {
            candidates.extend(rows.into_iter().filter_map(|sticker| {
                let raw = sticker.raw.as_deref()?;
                let message = wa::Message::decode_from_slice(raw).ok()?;
                let found = sticker_of(unwrapped_base(message.get_base_message()))?;
                (sticker_hash(found.file_sha256.as_deref(), None).as_deref() == Some(hash))
                    .then_some(sticker.path)
            }));
        }
        candidates.extend(
            self.sticker_packs()
                .into_iter()
                .flat_map(|pack| pack.stickers)
                .filter(|path| {
                    path.file_stem()
                        .is_some_and(|stem| stem.to_string_lossy() == hash)
                }),
        );
        candidates.into_iter().find(|path| {
            std::fs::read(path)
                .is_ok_and(|bytes| super::super::sticker_store::content_hash(&bytes) == hash)
        })
    }

    /// Fetches favorites the phone named whose files never arrived, such as
    /// one whose download failed or that came while offline.
    pub(super) fn fetch_missing_favorites(&mut self) {
        let dir = self.dirs.saved_sticker_dir();
        let missing: Vec<String> = match self.archive.favorite_stickers_from_phone() {
            Ok(hashes) => hashes
                .into_iter()
                .filter(|hash| !dir.join(format!("{hash}.webp")).exists())
                .collect(),
            Err(error) => {
                log::warn!("could not list favorite stickers to fetch: {error}");
                return;
            }
        };
        // Copies already on this computer first; only the rest need the servers.
        let mut owed = Vec::new();
        for hash in missing {
            if !self.copy_local_favorite(&hash) && !self.favorite_recently_gone(&hash) {
                owed.push(hash);
            }
        }
        let missing = owed;
        if !missing.is_empty() {
            log::info!(
                "fetching {} favorite stickers from the phone, a few at a time",
                missing.len()
            );
        }
        for hash in missing {
            self.sticker_pace.push(hash);
        }
        self.pump_favorite_stickers();
    }

    /// Starts the next favorites in line, unless the server asked to wait.
    pub(super) fn pump_favorite_stickers(&mut self) {
        if self.client.is_none() || self.sticker_pace.is_empty() {
            return;
        }
        for hash in self
            .sticker_pace
            .take(Instant::now(), self.favorite_fetches.len())
        {
            self.fetch_favorite(hash);
        }
    }

    /// Whether this favorite's file was gone from the servers not long ago,
    /// so asking again on this connection would only spend the rate limit.
    fn favorite_recently_gone(&self, hash: &str) -> bool {
        self.archive
            .meta(&format!("favorite_sticker_gone:{hash}"))
            .ok()
            .flatten()
            .and_then(|at| at.parse::<u64>().ok())
            .is_some_and(|at| {
                (crate::util::now().max(0) as u64).saturating_sub(at)
                    < super::sticker_pace::GONE_FOR.as_secs()
            })
    }

    /// Keeps a fetched favorite only when it is the sticker the phone named.
    pub(super) fn favorite_fetched(&mut self, hash: &str, result: Result<PathBuf, String>) {
        self.favorite_fetches.remove(hash);
        match result {
            Ok(path) => {
                let matches = std::fs::read(&path)
                    .is_ok_and(|bytes| super::super::sticker_store::content_hash(&bytes) == hash);
                if matches {
                    log::info!("favorite sticker fetched from the phone");
                    self.sync_favorite_audio_sidecar(hash, Some(&path));
                } else {
                    log::warn!("a favorite sticker did not match its hash");
                    let _ = std::fs::remove_file(&path);
                }
                self.emit_stickers();
            }
            Err(error) if super::sticker_pace::rate_limited(&error) => {
                log::warn!("favorite sticker downloads paused: the server asked to slow down");
                self.sticker_pace.limited(Instant::now());
                self.sticker_pace.push(hash.to_owned());
            }
            // Gone from the servers: rest a week rather than ask each time.
            Err(error) if super::sticker_pace::gone(&error) => {
                log::warn!(
                    "a favorite sticker is no longer on WhatsApp's servers; asking again in a week"
                );
                let _ = self.archive.set_meta(
                    &format!("favorite_sticker_gone:{hash}"),
                    &crate::util::now().to_string(),
                );
            }
            // The phone's record stays, so the next connection tries again.
            Err(error) => log::warn!(
                "could not fetch a favorite sticker; retrying on the next connection: {}",
                redacted(&error)
            ),
        }
    }

    /// Favorites saved on the phone before ZapFast followed them, and the
    /// phone's "Keep chats archived", were already consumed by earlier syncs,
    /// and incremental syncs never repeat them. Rebuilds the collection
    /// holding them once, so they replay.
    pub(super) fn recover_favorites(&mut self) {
        if self.favorites_recovered
            || self.favorites_recovering
            || !matches!(self.status, LinkStatus::Connected)
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.favorites_recovering = true;
        log::info!("reading favorite stickers and chat settings from the phone");
        let commands = self.commands.clone();
        tokio::spawn(async move {
            use whatsapp_rust::WAPatchName;
            let complete = match client
                .resync_app_state(
                    [WAPatchName::RegularLow],
                    whatsapp_rust::AppStateResyncMode::Snapshot,
                )
                .await
            {
                Ok(report) => report.synced.contains(&WAPatchName::RegularLow),
                Err(error) => {
                    log::warn!(
                        "could not read favorite stickers and chat settings from the phone: {error}"
                    );
                    false
                }
            };
            let _ = commands.send(Command::FavoritesRecovered { complete });
        });
    }

    /// The one-time favorites replay finished, or waits for the next
    /// connection.
    pub(super) fn favorites_recovered(&mut self, complete: bool) {
        self.favorites_recovering = false;
        if !complete {
            log::warn!(
                "favorite stickers and chat settings from the phone not read yet; retrying on the next connection"
            );
            return;
        }
        self.favorites_recovered = true;
        for key in [FAVORITES_RECOVERED, UNARCHIVE_SETTING_RECOVERED] {
            if let Err(error) = self.archive.set_meta(key, "complete") {
                log::warn!("could not record the chat settings replay: {error}");
            }
        }
    }

    /// Downloads a pack shared in a chat into the cache and shows it. A pack
    /// opened before shows again without downloading.
    pub(super) fn view_sticker_pack(&mut self, chat: &str, message: &str) {
        let pack = self
            .archive
            .raw(chat, message)
            .ok()
            .flatten()
            .and_then(|raw| wa::Message::decode_from_slice(&raw).ok())
            .and_then(|message| {
                message
                    .get_base_message()
                    .sticker_pack_message
                    .as_option()
                    .cloned()
            });
        let Some(pack) = pack else {
            self.emit(Event::StickerPackPreview(Err(
                "This sticker pack is no longer available".to_owned(),
            )));
            return;
        };
        let name = pack.name.clone().unwrap_or_default();
        let publisher = pack.publisher.clone().unwrap_or_default();
        let id = pack
            .sticker_pack_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| message.to_owned());
        let dir = self
            .dirs
            .sticker_cache_dir()
            .join("shared")
            .join(sanitize(&id));
        let cached = dir
            .parent()
            .map(super::super::sticker_store::packs)
            .unwrap_or_default()
            .into_iter()
            .find(|listed| listed.dir == dir);
        if let Some(mut cached) = cached {
            cached.name = name;
            self.emit(Event::StickerPackPreview(Ok((cached, publisher))));
            return;
        }
        let Some(client) = self.client.clone() else {
            self.emit(Event::StickerPackPreview(Err(
                "Connect to WhatsApp to open this sticker pack".to_owned(),
            )));
            return;
        };
        if attachment_is_too_large(pack.file_length) {
            self.emit(Event::StickerPackPreview(Err(
                ATTACHMENT_LIMIT_ERROR.to_owned()
            )));
            return;
        }
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let result = async {
                let zip = client
                    .download(&pack, Default::default())
                    .await
                    .map_err(|error| format!("Could not download the sticker pack: {error}"))?;
                let stickers: Vec<(String, Vec<String>)> = pack
                    .stickers
                    .iter()
                    .filter_map(|sticker| {
                        Some((sticker.file_name.clone()?, sticker.emojis.clone()))
                    })
                    .collect();
                let tray = pack.tray_icon_file_name.clone();
                let target = dir.clone();
                let label = name.clone();
                let stickers = tokio::task::spawn_blocking(move || {
                    super::super::sticker_import::extract_whatsapp_pack(
                        &zip,
                        &stickers,
                        tray.as_deref(),
                        &label,
                        &target,
                    )
                })
                .await
                .map_err(|error| error.to_string())??;
                Ok((
                    crate::model::StickerPack {
                        name,
                        dir,
                        stickers,
                        local: false,
                    },
                    publisher,
                ))
            }
            .await;
            let _ = commands.send(Command::StickerPackViewed { result });
        });
    }

    /// Copies a viewed pack into the packs here, under its own name.
    pub(super) fn add_sticker_pack(&mut self, dir: &Path, name: &str) {
        let root = self.dirs.sticker_cache_dir();
        if !dir.starts_with(&root) {
            return;
        }
        match super::super::sticker_import::copy_pack(dir, &self.packs_dir(), name) {
            Ok(name) => {
                self.emit_stickers();
                self.emit(Event::Info(format!("Added sticker pack \"{name}\"")));
            }
            Err(error) => self.emit(Event::Error(format!("Could not add sticker pack: {error}"))),
        }
    }

    /// Sends one of our packs to a chat as a WhatsApp sticker pack.
    pub(super) fn send_sticker_pack(&mut self, chat: ChatId, dir: PathBuf) {
        let Some(client) = self.client.clone() else {
            self.emit(Event::Error("Not connected to WhatsApp".to_owned()));
            return;
        };
        let Some(pack) = self
            .sticker_packs()
            .into_iter()
            .find(|pack| pack.dir == dir)
        else {
            return;
        };
        let publisher = self.me_name.clone().unwrap_or_default();
        let commands = self.commands.clone();
        let media = self.dirs.media_cache_dir();
        let me = self.me();
        tokio::spawn(async move {
            let outcome = async {
                let prepared =
                    prepare_sticker_pack(&client, pack.name, publisher, pack.stickers).await?;
                file_outbound(&client, &chat, &me, &media, prepared, None, Vec::new()).await
            }
            .await;
            match outcome {
                Ok((row, raw)) => {
                    let _ = commands.send(Command::Outbound {
                        chat,
                        row: Box::new(row),
                        raw,
                        turn: None,
                    });
                }
                Err(error) => {
                    let _ = commands.send(Command::Sent {
                        chat,
                        id: String::new(),
                        error: Some(format!("Could not send the sticker pack: {error}")),
                    });
                }
            }
        });
    }

    /// Applies a sticker the phone took out of Recent. Without a time the
    /// phone drops it unconditionally, so every earlier use goes.
    pub(super) fn recent_sticker_removed(&mut self, update: &wa_events::RemoveRecentStickerUpdate) {
        let Some(hash) = hash_of_filehash(&update.filehash) else {
            return;
        };
        let at = update
            .action
            .last_sticker_sent_ts
            .map(seconds)
            .unwrap_or_else(|| update.timestamp.timestamp());
        if let Err(error) = self.archive.remove_recent_sticker(&hash, at) {
            log::warn!("could not remove a recent sticker: {error}");
        }
        self.emit_stickers();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_sticker_pack_reads_as_a_pack_in_the_chat() {
        let message = {
            let mut proto = wa::Message::default();
            proto.sticker_pack_message = MessageField::some({
                let mut proto = wa::message::StickerPackMessage::default();
                proto.name = Some("Ducks".into());
                proto.publisher = Some("Ada".into());
                proto.caption = Some("  ".into());
                proto.stickers = vec![Default::default(); 3];
                proto
            });
            proto
        };
        assert_eq!(
            classify(&message),
            Some(Content::StickerPack {
                name: "Ducks".into(),
                publisher: "Ada".into(),
                count: 3,
                caption: None,
            })
        );
    }

    #[test]
    fn filehashes_and_content_hashes_name_the_same_sticker() {
        let hash = crate::backend::sticker_store::content_hash(b"sticker");
        let filehash = filehash_of_hash(&hash).expect("encodes");
        assert_eq!(filehash.len(), 44, "base64 of 32 bytes");
        assert_eq!(hash_of_filehash(&filehash).as_deref(), Some(hash.as_str()));
        assert!(hash_of_filehash("not base64!").is_none());
        assert!(hash_of_filehash("c2hvcnQ=").is_none(), "too short");
        assert!(filehash_of_hash("abc").is_none());
        // The same digest written without padding or URL-safe still names it.
        use base64::Engine;
        let digest = digest_of_hash(&hash).expect("digest");
        for engine in [
            base64::engine::general_purpose::STANDARD_NO_PAD,
            base64::engine::general_purpose::URL_SAFE,
            base64::engine::general_purpose::URL_SAFE_NO_PAD,
        ] {
            assert_eq!(
                hash_of_filehash(&engine.encode(&digest)).as_deref(),
                Some(hash.as_str())
            );
        }
    }

    /// Bytes standing in for a WebP sticker file, distinct per test.
    fn sticker_bytes(tag: &str) -> Vec<u8> {
        format!("RIFF....WEBPVP8L sticker {tag}").into_bytes()
    }

    /// A `favoriteSticker` change as the phone syncs it, in upstream's test
    /// format: indexed by the standard base64 SHA-256 of the sticker file,
    /// carrying the CDN references a companion fetches it by, stamped in
    /// milliseconds (`0` when the phone sent no timestamp, which upstream
    /// turns into the epoch).
    fn phone_favorite(
        bytes: &[u8],
        favorite: bool,
        at_ms: i64,
    ) -> wa_events::FavoriteStickerUpdate {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let filehash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes));
        let action = {
            let mut proto = wa::sync_action_value::StickerAction::default();
            proto.url =
                Some("https://mmg.whatsapp.net/v/t62.15575-24/sticker.enc?oh=x&oe=y".into());
            proto.file_enc_sha256 = Some(vec![9; 32]);
            proto.media_key = Some(vec![7; 32]);
            proto.mimetype = Some("image/webp".into());
            proto.height = Some(512);
            proto.width = Some(512);
            proto.direct_path = Some("/v/t62.15575-24/sticker.enc?oh=x&oe=y".into());
            proto.file_length = Some(bytes.len() as u64);
            proto.is_favorite = Some(favorite);
            proto.device_id_hint = Some(0);
            proto
        };
        wa_events::FavoriteStickerUpdate::builder()
            .filehash(filehash)
            .timestamp(whatsapp_rust::wacore::time::from_millis_or_now(at_ms))
            .action(Box::new(action))
            .from_full_sync(false)
            .build()
    }

    fn sticker_worker() -> (
        Worker,
        tempfile::TempDir,
        std::sync::mpsc::Receiver<Event>,
        mpsc::UnboundedReceiver<Command>,
    ) {
        let (mut worker, events, commands, _wa) = super::super::receipt_tests::worker();
        let root = tempfile::tempdir().expect("temp");
        worker.dirs = crate::paths::AppDirs::under(root.path()).as_account();
        (worker, root, events, commands)
    }

    fn favorites_listed(events: &std::sync::mpsc::Receiver<Event>) -> Option<Vec<PathBuf>> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::Stickers { favorites, .. } => Some(favorites),
                _ => None,
            })
            .last()
    }

    #[tokio::test]
    async fn the_recent_shelf_updates_once_its_batch_of_fetches_is_in() {
        let (mut worker, _root, events, _commands) = sticker_worker();
        worker.sticker_fetches = ["first", "second"].map(str::to_owned).into();
        let listed = |events: &std::sync::mpsc::Receiver<Event>| {
            events
                .try_iter()
                .filter(|event| matches!(event, Event::Stickers { .. }))
                .count()
        };
        worker
            .handle_command(Command::StickerFetched {
                hash: "first".into(),
                result: Err("offline".into()),
            })
            .await;
        assert_eq!(
            listed(&events),
            0,
            "the open grid is not reshuffled mid-batch"
        );
        worker
            .handle_command(Command::StickerFetched {
                hash: "second".into(),
                result: Err("offline".into()),
            })
            .await;
        assert_eq!(listed(&events), 1);
    }

    /// Opening the picker downloads many chat stickers at once; the shelves
    /// are listed once the batch is in, not once per sticker.
    #[tokio::test]
    async fn the_shelves_update_once_their_batch_of_downloads_is_in() {
        let (mut worker, _root, events, _commands) = sticker_worker();
        let chat = "a@s.whatsapp.net".to_owned();
        worker.sticker_downloads = [(chat.clone(), "1".into()), (chat.clone(), "2".into())].into();
        let listed = |events: &std::sync::mpsc::Receiver<Event>| {
            events
                .try_iter()
                .filter(|event| matches!(event, Event::Stickers { .. }))
                .count()
        };
        for (id, expected) in [("1", 0), ("2", 1)] {
            worker
                .handle_command(Command::Downloaded {
                    card: None,
                    chat: chat.clone(),
                    id: id.into(),
                    result: Err("offline".into()),
                })
                .await;
            assert_eq!(listed(&events), expected, "after download {id}");
        }
    }

    /// Archives a sticker we sent in `chat` whose file was never fetched,
    /// with the references a download needs.
    fn sent_sticker_without_file(worker: &Worker, chat: &str, id: &str, at: i64) {
        use crate::model::{Content, Media, MediaState};
        let mut message = crate::archive::tests::message(chat, id, at, true);
        message.content = Content::Sticker {
            media: Media {
                mime: "image/webp".into(),
                size: 100,
                width: Some(512),
                height: Some(512),
                album: None,
                path: None,
                state: MediaState::Idle,
            },
            animated: false,
            audio: None,
        };
        let mut sticker = wa::message::StickerMessage::default();
        sticker.direct_path = Some(format!("/v/t62.15575-24/{id}.enc"));
        sticker.media_key = Some(vec![1; 32]);
        sticker.file_enc_sha256 = Some(vec![2; 32]);
        sticker.file_sha256 = Some(vec![3; 32]);
        sticker.file_length = Some(100);
        sticker.mimetype = Some("image/webp".into());
        let mut raw = wa::Message::default();
        raw.sticker_message = MessageField::some(sticker);
        let raw = raw.encode_to_vec();
        worker
            .archive
            .insert_message(&message, Some(&raw))
            .expect("inserted");
    }

    /// A worker with a client that is built but never connected, so the
    /// downloads it starts never reach the network.
    async fn picker_worker() -> (
        Worker,
        tempfile::TempDir,
        Bot,
        mpsc::UnboundedReceiver<Command>,
        std::sync::mpsc::Receiver<Event>,
    ) {
        let (mut worker, root, events, commands) = sticker_worker();
        let store = whatsapp_rust::store::SqliteStore::open(
            &root.path().join("session.db").to_string_lossy(),
        )
        .await
        .expect("store");
        let bot = Bot::builder()
            .with_backend(store)
            .build()
            .await
            .expect("bot");
        worker.client = Some(bot.client());
        let chat = "a@s.whatsapp.net";
        worker.archive.ensure_chat(chat, "A").expect("chat");
        (worker, root, bot, commands, events)
    }

    /// Opening the picker once started every missing chat sticker at once,
    /// and the burst tripped the server's rate limit (#405).
    #[tokio::test]
    async fn the_picker_downloads_chat_stickers_a_few_at_a_time() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        for (index, id) in ["s1", "s2", "s3", "s4", "s5"].iter().enumerate() {
            sent_sticker_without_file(&worker, "a@s.whatsapp.net", id, index as i64);
        }
        worker.fetch_missing_stickers();
        assert_eq!(
            worker.sticker_downloads.len(),
            super::super::sticker_pace::IN_FLIGHT
        );
    }

    #[tokio::test]
    async fn a_rate_limited_chat_sticker_pauses_every_sticker_download() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        for (index, id) in ["s1", "s2", "s3"].iter().enumerate() {
            sent_sticker_without_file(&worker, &chat, id, index as i64);
        }
        worker.sticker_downloads = [(chat.clone(), "s3".to_owned())].into();
        worker
            .handle_command(Command::Downloaded {
                card: None,
                chat: chat.clone(),
                id: "s3".into(),
                result: Err(
                    "received a server error response: code=429, text='rate-overlimit'".into(),
                ),
            })
            .await;
        assert!(!worker.sticker_pace.open(Instant::now()));
        assert!(
            worker.sticker_downloads.is_empty(),
            "none start while paused"
        );
        assert!(
            worker.sticker_download_failed.is_empty(),
            "a rate-limited sticker is asked for again later"
        );
    }

    #[tokio::test]
    async fn a_failed_chat_sticker_is_not_asked_again_and_the_next_takes_its_place() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        // The newest comes first, so a retry would pick it again.
        for (at, id) in [(30, "s1"), (20, "s2"), (10, "s3")] {
            sent_sticker_without_file(&worker, &chat, id, at);
        }
        worker.sticker_downloads = [(chat.clone(), "s1".to_owned())].into();
        worker
            .handle_command(Command::Downloaded {
                card: None,
                chat: chat.clone(),
                id: "s1".into(),
                result: Err("Download failed with status: 403".into()),
            })
            .await;
        assert!(
            worker
                .sticker_download_failed
                .contains(&(chat.clone(), "s1".to_owned()))
        );
        let started: HashSet<_> = worker
            .sticker_downloads
            .iter()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(started, HashSet::from(["s2", "s3"]));
    }

    #[tokio::test]
    async fn picker_downloads_resume_once_the_rate_limit_pause_is_over() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        for (at, id) in [(30, "s1"), (20, "s2"), (10, "s3")] {
            sent_sticker_without_file(&worker, &chat, id, at);
        }
        worker.sticker_downloads = [(chat.clone(), "s1".to_owned())].into();
        worker
            .handle_command(Command::Downloaded {
                card: None,
                chat: chat.clone(),
                id: "s1".into(),
                result: Err(
                    "received a server error response: code=429, text='rate-overlimit'".into(),
                ),
            })
            .await;
        assert!(worker.sticker_resume, "the rest waits for the pause");
        worker.resume_sticker_fetches();
        assert!(
            worker.sticker_downloads.is_empty(),
            "nothing starts while paused"
        );
        // The pause is over.
        worker.sticker_pace = Default::default();
        worker.resume_sticker_fetches();
        assert!(!worker.sticker_resume);
        assert_eq!(
            worker.sticker_downloads.len(),
            super::super::sticker_pace::IN_FLIGHT
        );
    }

    #[tokio::test]
    async fn failed_chat_stickers_do_not_hide_the_ones_after_them() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        let failed = super::super::STICKER_FETCH_LIMIT;
        // The newest ones all failed earlier this session.
        for index in 0..failed + 3 {
            let id = format!("s{index}");
            sent_sticker_without_file(&worker, &chat, &id, 1000 - index as i64);
            if index < failed {
                worker.sticker_download_failed.insert((chat.clone(), id));
            }
        }
        worker.fetch_missing_stickers();
        assert_eq!(
            worker.sticker_downloads.len(),
            super::super::sticker_pace::IN_FLIGHT
        );
        assert!(
            worker
                .sticker_downloads
                .iter()
                .all(|key| !worker.sticker_download_failed.contains(key))
        );
    }

    /// Recent and chat stickers share one limit: the picker never has more
    /// than `IN_FLIGHT` downloads going between the two.
    #[tokio::test]
    async fn recent_and_chat_stickers_share_one_limit() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        for (index, hash) in ["r1", "r2", "r3"].iter().enumerate() {
            let mut raw = wa::StickerMetadata::default();
            raw.direct_path = Some(format!("/v/t62.15575-24/{hash}.enc"));
            raw.media_key = Some(vec![1; 32]);
            raw.file_enc_sha256 = Some(vec![2; 32]);
            raw.file_sha256 = Some(vec![3; 32]);
            raw.file_length = Some(100);
            raw.mimetype = Some("image/webp".into());
            let raw = raw.encode_to_vec();
            worker
                .archive
                .upsert_phone_sticker(hash, &raw, index as i64, 0.5)
                .expect("stored");
        }
        for (index, id) in ["s1", "s2", "s3"].iter().enumerate() {
            sent_sticker_without_file(&worker, "a@s.whatsapp.net", id, index as i64);
        }
        worker.fetch_missing_stickers();
        assert_eq!(
            worker.sticker_fetches.len() + worker.sticker_downloads.len(),
            super::super::sticker_pace::IN_FLIGHT
        );
    }

    /// A click on a sticker the picker is already fetching is not lost: if
    /// the picker's download fails, the sticker downloads again as the
    /// click, which may ask the phone to re-upload it.
    #[tokio::test]
    async fn a_click_during_a_picker_download_retries_it_with_a_re_upload() {
        let (mut worker, _root, _bot, _commands, _events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        sent_sticker_without_file(&worker, &chat, "s1", 1);
        worker.fetch_missing_stickers();
        let key = (chat.clone(), "s1".to_owned());
        assert!(worker.sticker_downloads.contains(&key));
        worker
            .handle_command(Command::Download {
                manual: true,
                card: None,
                chat: chat.clone(),
                message: "s1".into(),
            })
            .await;
        worker
            .handle_command(Command::Downloaded {
                card: None,
                chat: chat.clone(),
                id: "s1".into(),
                result: Err("Download failed with status: 403".into()),
            })
            .await;
        assert!(
            worker
                .downloads
                .contains(&(chat.clone(), "s1".to_owned(), None)),
            "it downloads again"
        );
        assert!(
            !worker.sticker_downloads.contains(&key),
            "as the click, so it may ask for a re-upload"
        );
        assert!(!worker.sticker_download_failed.contains(&key));
    }

    /// A clicked sticker that arrives on its second try refreshes the
    /// picker's shelves, as a picker download would.
    #[tokio::test]
    async fn a_clicked_retry_that_arrives_refreshes_the_shelves() {
        let (mut worker, root, _bot, _commands, events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        sent_sticker_without_file(&worker, &chat, "s1", 1);
        worker.fetch_missing_stickers();
        worker
            .handle_command(Command::Download {
                manual: true,
                card: None,
                chat: chat.clone(),
                message: "s1".into(),
            })
            .await;
        worker
            .handle_command(Command::Downloaded {
                card: None,
                chat: chat.clone(),
                id: "s1".into(),
                result: Err("Download failed with status: 403".into()),
            })
            .await;
        let listed = |events: &std::sync::mpsc::Receiver<Event>| {
            events
                .try_iter()
                .filter(|event| matches!(event, Event::Stickers { .. }))
                .count()
        };
        listed(&events);
        let file = root.path().join("s1.webp");
        std::fs::write(&file, b"webp").unwrap();
        worker
            .handle_command(Command::Downloaded {
                card: None,
                chat: chat.clone(),
                id: "s1".into(),
                result: Ok(file),
            })
            .await;
        assert_eq!(listed(&events), 1);
    }

    /// The paced backlog takes a while to come in, so the shelves refresh
    /// every few arrivals instead of only once it is all in, and once more
    /// when the last one lands.
    #[tokio::test]
    async fn the_shelves_refresh_every_few_picker_arrivals() {
        let (mut worker, root, _bot, _commands, events) = picker_worker().await;
        let chat = "a@s.whatsapp.net".to_owned();
        for index in 0..10 {
            sent_sticker_without_file(&worker, &chat, &format!("s{index}"), index);
        }
        worker.fetch_missing_stickers();
        let mut refreshed = Vec::new();
        let mut arrivals = 0;
        while let Some((chat, id)) = worker.sticker_downloads.iter().next().cloned() {
            let file = root.path().join(format!("{id}.webp"));
            std::fs::write(&file, b"webp").unwrap();
            events.try_iter().for_each(drop);
            worker
                .handle_command(Command::Downloaded {
                    card: None,
                    chat,
                    id,
                    result: Ok(file),
                })
                .await;
            arrivals += 1;
            if events
                .try_iter()
                .any(|event| matches!(event, Event::Stickers { .. }))
            {
                refreshed.push(arrivals);
            }
        }
        assert_eq!(arrivals, 10);
        assert_eq!(
            refreshed,
            vec![SHELF_REFRESH_EVERY, 2 * SHELF_REFRESH_EVERY, 10],
            "every {SHELF_REFRESH_EVERY} arrivals, and when the last lands"
        );
    }

    #[tokio::test]
    async fn logging_out_forgets_the_chat_stickers_that_failed() {
        let (mut worker, _root, _events, _commands) = sticker_worker();
        worker
            .sticker_download_failed
            .insert(("a@s.whatsapp.net".to_owned(), "s1".to_owned()));
        worker.on_logged_out().await;
        assert!(worker.sticker_download_failed.is_empty());
    }

    /// Archives a sticker someone sent in `chat`, with its file on disk.
    fn receive_sticker(
        worker: &Worker,
        root: &Path,
        chat: &str,
        id: &str,
        at: i64,
        bytes: &[u8],
    ) -> PathBuf {
        use crate::model::{Content, Media, MediaState};
        use sha2::{Digest, Sha256};
        let path = root.join(format!("{id}.webp"));
        std::fs::write(&path, bytes).expect("writes");
        let mut message = crate::archive::tests::message(chat, id, at, false);
        message.content = Content::Sticker {
            media: Media {
                mime: "image/webp".into(),
                size: bytes.len() as u64,
                width: Some(512),
                height: Some(512),
                album: None,
                path: Some(path.clone()),
                state: MediaState::Idle,
            },
            animated: false,
            audio: None,
        };
        let raw = {
            let mut proto = wa::Message::default();
            proto.sticker_message = MessageField::some({
                let mut proto = wa::message::StickerMessage::default();
                proto.file_sha256 = Some(Sha256::digest(bytes).to_vec());
                proto
            });
            proto
        }
        .encode_to_vec();
        worker
            .archive
            .insert_message(&message, Some(&raw))
            .expect("inserted");
        path
    }

    fn received_listed(events: &std::sync::mpsc::Receiver<Event>) -> Option<Vec<PathBuf>> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::Stickers { received, .. } => Some(received),
                _ => None,
            })
            .last()
    }

    #[test]
    fn a_received_sticker_is_listed_once_and_not_when_it_is_a_favorite() {
        let (mut worker, root, events, _commands) = sticker_worker();
        let chat = "a@s.whatsapp.net";
        worker.archive.ensure_chat(chat, "A").expect("chat");
        let duck = sticker_bytes("a duck sent twice");
        let newest = receive_sticker(&worker, root.path(), chat, "duck-2", 20, &duck);
        receive_sticker(&worker, root.path(), chat, "duck-1", 10, &duck);
        let star = sticker_bytes("already a favorite");
        let starred = receive_sticker(&worker, root.path(), chat, "star", 30, &star);
        crate::backend::sticker_store::save(&worker.dirs.saved_sticker_dir(), &starred)
            .expect("saves");

        worker.emit_stickers();

        assert_eq!(received_listed(&events), Some(vec![newest]));
    }

    /// A picker opened while lock state was unknown got an empty Received
    /// shelf; it fills once private content is shown, without reopening.
    #[test]
    fn received_stickers_arrive_once_private_content_is_shown() {
        let (mut worker, root, events, _commands) = sticker_worker();
        let chat = "a@s.whatsapp.net";
        worker.archive.ensure_chat(chat, "A").expect("chat");
        let duck = receive_sticker(
            &worker,
            root.path(),
            chat,
            "duck",
            10,
            &sticker_bytes("duck"),
        );
        worker.privacy_ready = false;
        worker.emit_stickers();
        assert_eq!(received_listed(&events), Some(Vec::new()));

        worker.reveal_private_content();

        assert_eq!(received_listed(&events), Some(vec![duck]));
    }

    /// Carmine's test: a sticker favorited on the phone never showed up. The
    /// phone favorites a sticker from its own tray, which ZapFast already has
    /// as one of the phone's recent stickers.
    #[test]
    fn a_sticker_favorited_on_the_phone_appears_in_favorites() {
        let (mut worker, _root, events, _commands) = sticker_worker();
        let bytes = sticker_bytes("from the phone's tray");
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        let cache = worker.dirs.sticker_cache_dir();
        std::fs::create_dir_all(&cache).expect("cache");
        let cached = cache.join("recent.webp");
        std::fs::write(&cached, &bytes).expect("writes");
        worker
            .archive
            .upsert_phone_sticker(&hash, b"meta", 100, 1.0)
            .expect("stores");
        worker
            .archive
            .set_sticker_path(&hash, &cached)
            .expect("stores");

        worker.favorite_sticker_update(&phone_favorite(&bytes, true, now_millis()));

        let saved = worker.dirs.saved_sticker_dir().join(format!("{hash}.webp"));
        assert_eq!(
            std::fs::read(&saved).ok(),
            Some(bytes),
            "saved as a favorite"
        );
        assert_eq!(favorites_listed(&events), Some(vec![saved]));
        let known = worker
            .archive
            .favorite_sticker(&hash)
            .expect("reads")
            .expect("row");
        assert!(known.favorite && known.pushed, "the phone already has it");
    }

    /// A favorite the phone names but that cannot be fetched now stays owed:
    /// the next connection fetches it instead of forgetting it.
    #[test]
    fn a_favorite_that_could_not_be_fetched_is_fetched_again() {
        let (mut worker, _root, _events, _commands) = sticker_worker();
        let bytes = sticker_bytes("not on this computer yet");
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        worker.favorite_sticker_update(&phone_favorite(&bytes, true, now_millis()));
        worker.favorite_fetched(&hash, Err("HTTP 410 https://mmg.example/v/x".to_owned()));
        assert_eq!(
            worker
                .archive
                .favorite_stickers_from_phone()
                .expect("lists"),
            vec![hash.clone()]
        );
        let stored = worker
            .archive
            .favorite_sticker(&hash)
            .expect("reads")
            .and_then(|known| known.action)
            .expect("the phone's references are kept for the retry");
        let action =
            wa::sync_action_value::StickerAction::decode_from_slice(&stored).expect("decodes");
        assert!(fetchable(&action));

        // By the next connection the sticker arrived in a pack.
        let pack = worker.packs_dir().join("Ducks");
        std::fs::create_dir_all(&pack).expect("pack");
        std::fs::write(pack.join(format!("{hash}.webp")), &bytes).expect("writes");
        worker.fetch_missing_favorites();
        let saved = worker.dirs.saved_sticker_dir().join(format!("{hash}.webp"));
        assert_eq!(std::fs::read(saved).ok(), Some(bytes));
    }

    /// Favorites with no copy here wait their turn instead of all going to
    /// the servers at once, and one whose file was gone from the servers is
    /// not asked for again on the next connection (#298, #307).
    #[test]
    fn missing_favorites_queue_and_a_gone_one_rests() {
        let (mut worker, _root, _events, _commands) = sticker_worker();
        let hashes: Vec<String> = (0..5)
            .map(|index| {
                let bytes = sticker_bytes(&format!("favorite {index}"));
                worker.favorite_sticker_update(&phone_favorite(&bytes, true, now_millis()));
                crate::backend::sticker_store::content_hash(&bytes)
            })
            .collect();
        worker.favorite_fetched(
            &hashes[0],
            Err("Download media not found/expired with status: 410".to_owned()),
        );
        worker.sticker_pace = Default::default();
        worker.fetch_missing_favorites();
        let queued = worker.sticker_pace.take(Instant::now(), 0);
        assert_eq!(queued.len(), 2, "two at a time");
        assert!(!queued.contains(&hashes[0]), "the gone one rests");
        let rest = worker.sticker_pace.take(Instant::now(), 0);
        let rest2 = worker.sticker_pace.take(Instant::now(), 0);
        assert_eq!(queued.len() + rest.len() + rest2.len(), 4);
        assert!(worker.sticker_pace.is_empty());
    }

    /// The phone's clock need not agree with this computer's. A change the
    /// phone makes after it received ours comes later in the sync, so it
    /// wins even when its timestamp reads earlier, or is missing.
    #[test]
    fn a_phone_change_wins_over_one_the_phone_already_has() {
        for phone_at in [now_millis() - 60_000, 0] {
            let (mut worker, root, _events, _commands) = sticker_worker();
            let bytes = sticker_bytes("favorited here first");
            let file = root.path().join("picked.webp");
            std::fs::write(&file, &bytes).expect("writes");
            worker.favorite_sticker(&file);
            let hash = crate::backend::sticker_store::content_hash(&bytes);
            let saved = worker.dirs.saved_sticker_dir().join(format!("{hash}.webp"));
            assert!(saved.exists());
            let here = worker
                .archive
                .favorite_sticker(&hash)
                .expect("reads")
                .expect("row");
            worker
                .archive
                .favorite_sticker_pushed(&hash, here.updated_at, Some(b"refs"))
                .expect("pushed");

            worker.favorite_sticker_update(&phone_favorite(&bytes, false, phone_at));

            assert!(
                !saved.exists(),
                "removed on the phone (timestamp {phone_at})"
            );
            let known = worker
                .archive
                .favorite_sticker(&hash)
                .expect("reads")
                .expect("row");
            assert!(!known.favorite && known.pushed);
            assert!(known.updated_at > 0, "a missing timestamp is stored as now");
        }
    }

    /// A change made here that the phone has not received yet is newer than
    /// the phone's, so it is kept and still sent.
    #[test]
    fn a_newer_change_on_its_way_to_the_phone_is_kept() {
        let (mut worker, root, _events, _commands) = sticker_worker();
        let bytes = sticker_bytes("favorited here while offline");
        let file = root.path().join("picked.webp");
        std::fs::write(&file, &bytes).expect("writes");
        worker.favorite_sticker(&file);
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        worker.favorite_sticker_update(&phone_favorite(&bytes, false, now_millis() - 60_000));
        let saved = worker.dirs.saved_sticker_dir().join(format!("{hash}.webp"));
        assert!(saved.exists());
        let known = worker
            .archive
            .favorite_sticker(&hash)
            .expect("reads")
            .expect("row");
        assert!(known.favorite && !known.pushed, "still to be sent");
    }

    /// The filehash is the plaintext SHA-256, which a sticker the phone holds
    /// no media key for needs to be fetched and checked by.
    #[test]
    fn a_favorite_download_carries_the_file_hash() {
        let bytes = sticker_bytes("plain");
        let update = phone_favorite(&bytes, true, 1);
        let hash = hash_of_filehash(&update.filehash).expect("hash");
        let mut action = (*update.action).clone();
        action.media_key = None;
        action.direct_path = None;
        action.url = Some("https://static.whatsapp.net/sticker?id=1".into());
        assert!(fetchable(&action));
        let download = FavoriteDownload {
            action,
            file_sha256: digest_of_hash(&hash).expect("digest"),
        };
        use sha2::{Digest, Sha256};
        assert_eq!(download.file_sha256(), Some(&Sha256::digest(&bytes)[..]));
        assert_eq!(
            download.static_url(),
            Some("https://static.whatsapp.net/sticker?id=1")
        );
        assert!(!download.is_encrypted());
        assert_eq!(
            redacted("HTTP 410 for https://mmg.whatsapp.net/v/t62/x?oh=1"),
            "HTTP 410 for <link>"
        );
    }

    #[test]
    fn sticker_references_unwraps_audio_sticker_wrapper_and_preserves_image_hash() {
        use sha2::{Digest, Sha256};
        let (worker, root, _events, _commands) = sticker_worker();
        let bytes = sticker_bytes("wrapped-audio-sticker");
        let digest = Sha256::digest(&bytes).to_vec();
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        let chat = "573001112233@s.whatsapp.net";
        worker.archive.ensure_chat(chat, "Ana").expect("chat");

        let mut sticker_proto = wa::message::StickerMessage::default();
        sticker_proto.file_sha256 = Some(digest);
        sticker_proto.file_enc_sha256 = Some(vec![7; 32]);
        sticker_proto.media_key = Some(vec![9; 32]);
        sticker_proto.direct_path = Some("/v/t62.15575-24/wrapped-audio.enc".into());
        sticker_proto.mimetype = Some("image/webp".into());
        sticker_proto.width = Some(512);
        sticker_proto.height = Some(512);
        let mut inner = wa::Message::default();
        inner.sticker_message = MessageField::some(sticker_proto);
        let mut audio_proto = wa::message::AudioMessage::default();
        audio_proto.mimetype = Some("audio/ogg; codecs=opus".into());
        audio_proto.file_length = Some(4321);
        inner.audio_message = MessageField::some(audio_proto);
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(inner);
        let mut raw_msg = wa::Message::default();
        raw_msg.audio_sticker_message = MessageField::some(wrapper);
        let raw_bytes = raw_msg.encode_to_vec();

        let webp_path = root.path().join("chat-sticker.webp");
        std::fs::write(&webp_path, &bytes).expect("writes sticker");
        let archived = crate::archive::ArchivedSticker {
            path: webp_path.clone(),
            raw: Some(raw_bytes.clone()),
            last_used: 123,
        };
        assert_eq!(archived_hash(&archived), hash);

        let mut sticker_media = media(
            Some(&"image/webp".to_owned()),
            Some(bytes.len() as u64),
            Some(512),
            Some(512),
        );
        sticker_media.path = Some(webp_path);
        let audio_media = media(Some(&"audio/ogg; codecs=opus".to_owned()), Some(4321), None, None);
        let mut row = crate::archive::tests::message(chat, "st-1", 100, false);
        row.content = Content::Sticker {
            media: sticker_media,
            animated: false,
            audio: Some(audio_media),
        };
        worker
            .archive
            .insert_message(&row, Some(&raw_bytes))
            .expect("archives");

        let refs = worker
            .sticker_references(&hash)
            .expect("finds unwrapped references");
        assert_eq!(
            refs.direct_path.as_deref(),
            Some("/v/t62.15575-24/wrapped-audio.enc")
        );

        let mut meta = wa::StickerMetadata::default();
        meta.direct_path = Some("/v/t62/meta".into());
        meta.image_hash = Some("img-hash-1".into());
        assert_eq!(
            action_of_metadata(&meta).image_hash.as_deref(),
            Some("img-hash-1")
        );
    }

    #[test]
    fn unfavoriting_from_phone_also_removes_audio_sidecar() {
        let (mut worker, _root, _events, _commands) = sticker_worker();
        let bytes = sticker_bytes("remove-with-audio");
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        let dir = worker.dirs.saved_sticker_dir();
        std::fs::create_dir_all(&dir).expect("creates dir");
        let webp = dir.join(format!("{hash}.webp"));
        let audio = dir.join(format!("{hash}.audio.ogg"));
        std::fs::write(&webp, &bytes).expect("writes webp");
        std::fs::write(&audio, b"OggS").expect("writes audio");

        worker.favorite_sticker_update(&phone_favorite(&bytes, false, now_millis()));
        assert!(!webp.exists());
        assert!(!audio.exists());
    }

    #[test]
    fn waproto_sticker_action_and_metadata_roundtrip_audio_fields() {
        let mut audio = wa::message::AudioMessage::default();
        audio.url = Some("https://mmg.whatsapp.net/v/t62/audio".into());
        audio.mimetype = Some("audio/ogg; codecs=opus".into());
        audio.file_sha256 = Some(vec![1; 32]);
        audio.file_length = Some(4321);
        audio.seconds = Some(3);
        audio.media_key = Some(vec![2; 32]);
        audio.file_enc_sha256 = Some(vec![3; 32]);
        audio.direct_path = Some("/v/t62/audio.enc".into());
        audio.media_key_timestamp = Some(1_700_000_000);
        audio.waveform = Some(vec![0, 50, 100]);
        audio.ptt = Some(true);

        let sanitized = sticker_audio_for_sync(&audio);
        assert_eq!(sanitized.ptt, None);
        assert_eq!(sanitized.seconds, Some(3));
        assert_eq!(sanitized.direct_path.as_deref(), Some("/v/t62/audio.enc"));

        let mut action = wa::sync_action_value::StickerAction::default();
        action.direct_path = Some("/v/t62/sticker.enc".into());
        action.audio = MessageField::some(sanitized.clone());
        let decoded_action =
            wa::sync_action_value::StickerAction::decode_from_slice(&action.encode_to_vec())
                .expect("decodes StickerAction");
        let decoded_audio = decoded_action.audio.as_option().expect("audio field 14");
        assert_eq!(decoded_audio.direct_path.as_deref(), Some("/v/t62/audio.enc"));
        assert_eq!(decoded_audio.file_length, Some(4321));
        assert_eq!(decoded_audio.waveform.as_deref(), Some([0u8, 50, 100].as_slice()));

        let mut meta = wa::StickerMetadata::default();
        meta.direct_path = Some("/v/t62/meta.enc".into());
        meta.audio = MessageField::some(sanitized);
        let decoded_meta =
            wa::StickerMetadata::decode_from_slice(&meta.encode_to_vec()).expect("decodes meta");
        assert_eq!(
            decoded_meta
                .audio
                .as_option()
                .and_then(|item| item.direct_path.as_deref()),
            Some("/v/t62/audio.enc")
        );
    }

    #[test]
    fn action_of_message_and_sticker_references_preserve_audio_track() {
        let (worker, root, _events, _commands) = sticker_worker();
        let bytes = sticker_bytes("audio-fav-sync");
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        let chat = "573000000001@s.whatsapp.net";

        let mut sticker = wa::message::StickerMessage::default();
        sticker.url = Some("https://mmg.whatsapp.net/v/t62/sticker".into());
        sticker.direct_path = Some("/v/t62/sticker.enc".into());
        sticker.media_key = Some(vec![7; 32]);
        sticker.file_enc_sha256 = Some(vec![8; 32]);
        sticker.file_sha256 = digest_of_hash(&hash);

        let mut audio = wa::message::AudioMessage::default();
        audio.url = Some("https://mmg.whatsapp.net/v/t62/audio".into());
        audio.direct_path = Some("/v/t62/audio.enc".into());
        audio.media_key = Some(vec![9; 32]);
        audio.file_enc_sha256 = Some(vec![10; 32]);
        audio.file_sha256 = Some(vec![11; 32]);
        audio.mimetype = Some("audio/ogg; codecs=opus".into());
        audio.file_length = Some(2048);

        let mut wrapper = wa::message::FutureProofMessage::default();
        let mut inner = wa::Message::default();
        inner.sticker_message = MessageField::some(sticker);
        inner.audio_message = MessageField::some(audio);
        wrapper.message = MessageField::some(inner);
        let mut raw = wa::Message::default();
        raw.audio_sticker_message = MessageField::some(wrapper);
        let raw_bytes = raw.encode_to_vec();

        let webp_path = root.path().join("chat-audio-sticker.webp");
        std::fs::write(&webp_path, &bytes).expect("writes sticker");
        let mut row = crate::archive::tests::message(chat, "st-aud-1", 200, false);
        let mut sticker_media = media(Some(&"image/webp".to_owned()), Some(bytes.len() as u64), None, None);
        sticker_media.path = Some(webp_path);
        let audio_media = media(Some(&"audio/ogg; codecs=opus".to_owned()), Some(2048), None, None);
        row.content = Content::Sticker {
            media: sticker_media,
            animated: false,
            audio: Some(audio_media),
        };
        worker
            .archive
            .insert_message(&row, Some(&raw_bytes))
            .expect("archives audio sticker");

        let refs = worker.sticker_references(&hash).expect("finds refs");
        let ref_audio = refs.audio.as_option().expect("preserves audio in StickerAction");
        assert_eq!(ref_audio.direct_path.as_deref(), Some("/v/t62/audio.enc"));
        assert_eq!(ref_audio.mimetype.as_deref(), Some("audio/ogg; codecs=opus"));
    }

    #[test]
    fn repair_audio_favorites_requeues_only_favorites_missing_audio_metadata() {
        let (mut worker, _root, _events, _commands) = sticker_worker();
        let dir = worker.dirs.saved_sticker_dir();
        std::fs::create_dir_all(&dir).expect("creates dir");

        // Case 1: pushed audio favorite whose stored StickerAction lacks field 14.
        let bytes_missing = sticker_bytes("missing-audio-meta");
        let hash_missing = crate::backend::sticker_store::content_hash(&bytes_missing);
        std::fs::write(dir.join(format!("{hash_missing}.webp")), &bytes_missing).unwrap();
        std::fs::write(dir.join(format!("{hash_missing}.audio.ogg")), b"OggS").unwrap();
        let mut old_action = wa::sync_action_value::StickerAction::default();
        old_action.direct_path = Some("/v/t62/old.enc".into());
        old_action.is_favorite = Some(true);
        worker
            .archive
            .set_favorite_sticker(&hash_missing, true, 1_000, Some(&old_action.encode_to_vec()), true)
            .unwrap();

        // Case 2: pushed audio favorite whose StickerAction already carries complete audio field 14.
        let bytes_ok = sticker_bytes("has-audio-meta");
        let hash_ok = crate::backend::sticker_store::content_hash(&bytes_ok);
        std::fs::write(dir.join(format!("{hash_ok}.webp")), &bytes_ok).unwrap();
        std::fs::write(dir.join(format!("{hash_ok}.audio.ogg")), b"OggS").unwrap();
        let mut good_action = wa::sync_action_value::StickerAction::default();
        good_action.direct_path = Some("/v/t62/good.enc".into());
        good_action.is_favorite = Some(true);
        let mut good_audio = wa::message::AudioMessage::default();
        good_audio.direct_path = Some("/v/t62/good-audio.enc".into());
        good_audio.seconds = Some(2);
        good_audio.media_key = Some(vec![1; 32]);
        good_audio.file_sha256 = Some(vec![2; 32]);
        good_audio.file_enc_sha256 = Some(vec![3; 32]);
        good_audio.file_length = Some(1024);
        good_action.audio = MessageField::some(good_audio);
        worker
            .archive
            .set_favorite_sticker(&hash_ok, true, 1_000, Some(&good_action.encode_to_vec()), true)
            .unwrap();

        // Case 3: pushed audio favorite whose StickerAction omitted `seconds` (like v2.1.6).
        let bytes_incomplete = sticker_bytes("incomplete-audio-meta");
        let hash_incomplete = crate::backend::sticker_store::content_hash(&bytes_incomplete);
        std::fs::write(dir.join(format!("{hash_incomplete}.webp")), &bytes_incomplete).unwrap();
        std::fs::write(dir.join(format!("{hash_incomplete}.audio.ogg")), b"OggS").unwrap();
        let mut incomplete_action = wa::sync_action_value::StickerAction::default();
        incomplete_action.direct_path = Some("/v/t62/inc.enc".into());
        incomplete_action.is_favorite = Some(true);
        let mut incomplete_audio = wa::message::AudioMessage::default();
        incomplete_audio.direct_path = Some("/v/t62/inc-audio.enc".into());
        incomplete_audio.media_key = Some(vec![4; 32]);
        incomplete_audio.file_sha256 = Some(vec![5; 32]);
        incomplete_audio.file_enc_sha256 = Some(vec![6; 32]);
        incomplete_audio.file_length = Some(512);
        incomplete_action.audio = MessageField::some(incomplete_audio);
        worker
            .archive
            .set_favorite_sticker(
                &hash_incomplete,
                true,
                1_000,
                Some(&incomplete_action.encode_to_vec()),
                true,
            )
            .unwrap();

        let queued = worker.repair_audio_favorites(false);
        assert_eq!(queued, 2);

        let repaired = worker.archive.favorite_sticker(&hash_missing).unwrap().unwrap();
        assert!(!repaired.pushed, "missing audio favorite must be marked unpushed");
        assert!(repaired.updated_at >= 1_002, "timestamp must advance by >= 2");
        assert!(worker.audio_repush.contains(&hash_missing));

        let repaired_inc = worker
            .archive
            .favorite_sticker(&hash_incomplete)
            .unwrap()
            .unwrap();
        assert!(!repaired_inc.pushed, "incomplete audio favorite must be re-queued");
        assert!(repaired_inc.updated_at >= 1_002);
        assert!(worker.audio_repush.contains(&hash_incomplete));

        let untouched = worker.archive.favorite_sticker(&hash_ok).unwrap().unwrap();
        assert!(untouched.pushed, "already-complete audio favorite stays pushed");
        assert_eq!(untouched.updated_at, 1_000);
        assert!(!worker.audio_repush.contains(&hash_ok));
    }

    #[test]
    fn sticker_audio_metrics_computes_duration_and_waveform() {
        let samples = vec![0.25f32; crate::voice::RATE as usize * 2];
        let ogg = crate::voice::encode(&samples).expect("encodes opus");
        let (seconds, waveform) = super::sticker_audio_metrics(&ogg);
        assert_eq!(seconds, 2);
        let bars = waveform.expect("waveform");
        assert_eq!(bars.len(), crate::voice::BARS);

        let (fallback_secs, fallback_wave) = super::sticker_audio_metrics(b"not-ogg");
        assert_eq!(fallback_secs, 1);
        assert_eq!(fallback_wave, None);
    }

    #[test]
    fn audio_replace_echo_is_ignored_while_real_unfavorite_removes() {
        let (mut worker, _root, _events, _commands) = sticker_worker();
        let bytes = sticker_bytes("replace-echo");
        let hash = crate::backend::sticker_store::content_hash(&bytes);
        let dir = worker.dirs.saved_sticker_dir();
        std::fs::create_dir_all(&dir).expect("creates dir");
        let webp = dir.join(format!("{hash}.webp"));
        let audio = dir.join(format!("{hash}.audio.ogg"));
        std::fs::write(&webp, &bytes).expect("writes webp");
        std::fs::write(&audio, b"OggS").expect("writes audio");

        let echo_ts = now_millis();
        worker.audio_replace_echoes.insert(hash.clone(), echo_ts);
        worker.favorite_sticker_update(&phone_favorite(&bytes, false, echo_ts));
        assert!(webp.exists(), "self-echo must not delete webp");
        assert!(audio.exists(), "self-echo must not delete audio");
        assert!(!worker.audio_replace_echoes.contains_key(&hash));

        worker.favorite_sticker_update(&phone_favorite(&bytes, false, echo_ts + 50));
        assert!(!webp.exists(), "real unfavorite deletes webp");
        assert!(!audio.exists(), "real unfavorite deletes audio");
    }
}
