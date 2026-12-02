//! Real-time and history-sync ingestion, persistence, media downloads, read
//! receipts, and user saving for WhatsApp Status updates (`status@broadcast`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use whatsapp_rust::prelude::{Jid, MessageBuilderExt, MessageExt, wa};
use whatsapp_rust::types::message::MessageInfo;
use whatsapp_rust::wacore::download::Downloadable;
use whatsapp_rust::waproto::buffa::Message as _;

use super::{
    ATTACHMENT_DOWNLOAD_LIMIT, ATTACHMENT_LIMIT_ERROR, Command, Event, Worker,
    attachment_deadline, attachment_is_too_large, classify, download_attachment, media_path,
    outgoing_text, seconds, send_outgoing, silence_everyone, thumbnail_of, with_attachment_deadline,
};
use crate::model::{ChatId, Content, Delivery, Message, Quoted, STATUS_TTL_SECS, StatusItem};

/// Parsed WhatsApp status from `HistorySync.status_v3_messages`.
pub(super) struct ParsedStatus {
    pub id: String,
    pub sender: Option<String>,
    pub from_me: bool,
    pub push_name: Option<String>,
    pub timestamp: i64,
    pub content: Content,
    pub background_argb: Option<u32>,
    pub thumbnail: Option<Vec<u8>>,
    pub raw: Vec<u8>,
}

fn supported_status_content(content: &Content) -> bool {
    matches!(
        content,
        Content::Text { .. }
            | Content::Image { .. }
            | Content::Video { .. }
            | Content::Audio { .. }
    )
}

pub(super) fn parse_history_statuses(messages: &[wa::WebMessageInfo], now: i64) -> Vec<ParsedStatus> {
    let mut parsed = Vec::new();
    for info in messages {
        let Some(key) = info.key.as_option() else {
            continue;
        };
        let Some(id) = key.id.clone().filter(|id| !id.is_empty()) else {
            continue;
        };
        let timestamp = info.message_timestamp.map_or(0, |ts| seconds(ts as i64));
        if timestamp <= 0 || now.saturating_sub(timestamp) > STATUS_TTL_SECS {
            continue;
        }
        let Some(body) = info.message.as_option() else {
            continue;
        };
        let Some(content) = classify(body) else {
            continue;
        };
        if !supported_status_content(&content) {
            continue;
        }
        let base = body.get_base_message();
        let background_argb = base
            .extended_text_message
            .as_option()
            .and_then(|ext| ext.background_argb);
        let thumbnail = thumbnail_of(base);
        let from_me = key.from_me.unwrap_or(false);
        let sender = info
            .participant
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| key.participant.clone());
        let push_name = info
            .push_name
            .clone()
            .filter(|name| !name.trim().is_empty());
        parsed.push(ParsedStatus {
            id,
            sender,
            from_me,
            push_name,
            timestamp,
            content,
            background_argb,
            thumbnail,
            raw: body.encode_to_vec(),
        });
    }
    parsed
}

fn save_status_file_dialog(source: PathBuf, suggested_name: String, events: std::sync::mpsc::Sender<Event>, waker: super::Waker) {
    tokio::task::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Save status")
            .set_file_name(&suggested_name);
        if let Some(downloads) = directories::UserDirs::new()
            .and_then(|dirs| dirs.download_dir().map(Path::to_path_buf))
        {
            dialog = dialog.set_directory(downloads);
        }
        let Some(target) = dialog.save_file() else {
            return;
        };
        let event = match std::fs::copy(&source, &target) {
            Ok(_) => Event::Info(format!(
                "Saved {}",
                target.file_name().map_or_else(
                    || suggested_name.clone(),
                    |name| name.to_string_lossy().into_owned()
                )
            )),
            Err(error) => Event::Error(format!("Could not save the status: {error}")),
        };
        let _ = events.send(event);
        waker.wake();
    });
}

impl Worker {
    /// Prunes expired (>24h) statuses from SQLite and cache, returning active statuses.
    pub(super) fn load_recent_statuses(&self) -> Vec<StatusItem> {
        let cutoff = crate::util::now().saturating_sub(STATUS_TTL_SECS);
        if let Ok(expired_paths) = self.archive.prune_expired_statuses(cutoff) {
            for path in expired_paths {
                let _ = std::fs::remove_file(path);
            }
        }
        self.archive.recent_statuses(cutoff).unwrap_or_default()
    }

    pub(super) fn emit_statuses(&self) {
        self.emit(Event::Statuses(self.load_recent_statuses()));
    }

    /// Ingests an incoming or echoed `status@broadcast` message into SQLite and emits updates.
    pub(super) fn ingest_status(&mut self, message: &Arc<wa::Message>, info: &MessageInfo) {
        let base = message.get_base_message();
        if let Some(protocol) = base.protocol_message.as_option() {
            use wa::message::protocol_message::Type;
            if protocol.r#type == Some(Type::REVOKE)
                && let Some(target) = protocol.key.as_option().and_then(|key| key.id.clone())
            {
                if let Ok(Some(path)) = self.archive.delete_status(&target) {
                    let _ = std::fs::remove_file(path);
                }
                self.emit(Event::StatusDeleted(target));
                return;
            }
        }
        let timestamp = info.timestamp.timestamp();
        if timestamp <= 0 || crate::util::now().saturating_sub(timestamp) > STATUS_TTL_SECS {
            return;
        }
        let Some(content) = classify(message) else {
            return;
        };
        if !supported_status_content(&content) {
            return;
        }
        let from_me = info.source.is_from_me;
        let sender = if from_me {
            self.me()
        } else {
            self.canonical(&info.source.sender)
        };
        if sender.is_empty() {
            return;
        }
        let sender_name = (!info.push_name.is_empty()).then(|| info.push_name.to_string());
        let background_argb = base
            .extended_text_message
            .as_option()
            .and_then(|ext| ext.background_argb);
        let thumbnail = thumbnail_of(base);
        let item = StatusItem {
            id: info.id.to_string(),
            sender,
            sender_name,
            from_me,
            timestamp,
            content,
            background_argb,
            thumbnail,
            viewed: from_me,
        };
        if let Err(error) = self.archive.upsert_status(&item, &message.encode_to_vec()) {
            log::warn!("could not save status {}: {error}", item.id);
            return;
        }
        let saved = self.archive.status(&item.id).ok().flatten().unwrap_or(item);
        self.emit(Event::StatusUpserted(saved));
    }

    pub(super) fn file_history_statuses(&mut self, statuses: Vec<ParsedStatus>) {
        if statuses.is_empty() {
            return;
        }
        let mut filed = false;
        for parsed in statuses {
            let sender = if parsed.from_me {
                self.me()
            } else if let Some(raw_sender) = parsed.sender.as_deref() {
                self.canonical_str(raw_sender)
            } else {
                continue;
            };
            if sender.is_empty() {
                continue;
            }
            if let Some(name) = parsed.push_name.as_deref() {
                self.remember_push_name(&sender, name);
            }
            let item = StatusItem {
                id: parsed.id,
                sender,
                sender_name: parsed.push_name,
                from_me: parsed.from_me,
                timestamp: parsed.timestamp,
                content: parsed.content,
                background_argb: parsed.background_argb,
                thumbnail: parsed.thumbnail,
                viewed: parsed.from_me,
            };
            if self.archive.upsert_status(&item, &parsed.raw).is_ok() {
                filed = true;
            }
        }
        if filed {
            self.emit_statuses();
        }
    }

    pub(super) fn mark_status_viewed(&self, id: String, sender: String, receipts: bool) {
        let newly_viewed = self.archive.mark_status_viewed(&id).unwrap_or(false);
        if !newly_viewed || !receipts || sender.is_empty() || sender == self.me() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(sender_jid) = Self::jid_of(&sender) else {
            return;
        };
        let status_jid = Jid::status_broadcast();
        tokio::spawn(async move {
            if let Err(error) = client
                .mark_as_read(&status_jid, Some(&sender_jid), &[id.as_str()])
                .await
            {
                log::debug!("status read receipt not sent for {id}: {error}");
            }
        });
    }

    pub(super) fn download_or_save_status_media(
        &self,
        id: String,
        save_as: Option<String>,
    ) {
        if let Ok(Some(item)) = self.archive.status(&id)
            && let Some(path) = item
                .content
                .media()
                .and_then(|media| media.path.as_ref())
                .filter(|path| path.is_file())
                .cloned()
        {
            if let Some(name) = save_as {
                save_status_file_dialog(path, name, self.events.clone(), self.waker.clone());
            } else {
                self.emit(Event::StatusUpserted(item));
            }
            return;
        }
        let Some(client) = self.client.clone() else {
            self.emit(Event::StatusMediaFailed {
                id,
                error: "Not connected to WhatsApp".to_owned(),
            });
            return;
        };
        let raw = self.archive.status_raw(&id).ok().flatten();
        let Some(message) = raw.and_then(|bytes| wa::Message::decode_from_slice(&bytes).ok()) else {
            self.emit(Event::StatusMediaFailed {
                id,
                error: "Status download keys are missing".to_owned(),
            });
            return;
        };
        let base = message.get_base_message();
        let (downloadable, mime): (Box<dyn Downloadable>, String) =
            if let Some(image) = base.image_message.as_option() {
                (
                    Box::new(image.clone()),
                    image.mimetype.clone().unwrap_or_else(|| "image/jpeg".to_owned()),
                )
            } else if let Some(video) = base
                .video_message
                .as_option()
                .or(base.ptv_message.as_option())
            {
                (
                    Box::new(video.clone()),
                    video.mimetype.clone().unwrap_or_else(|| "video/mp4".to_owned()),
                )
            } else if let Some(audio) = base.audio_message.as_option() {
                (
                    Box::new(audio.clone()),
                    audio
                        .mimetype
                        .clone()
                        .unwrap_or_else(|| "audio/ogg; codecs=opus".to_owned()),
                )
            } else {
                self.emit(Event::StatusMediaFailed {
                    id,
                    error: "This status has no downloadable file".to_owned(),
                });
                return;
            };
        let limit = if save_as.is_some() {
            u64::MAX
        } else {
            if attachment_is_too_large(downloadable.file_length()) {
                self.emit(Event::StatusMediaFailed {
                    id,
                    error: ATTACHMENT_LIMIT_ERROR.to_owned(),
                });
                return;
            }
            ATTACHMENT_DOWNLOAD_LIMIT
        };
        let deadline = attachment_deadline(downloadable.file_length());
        let dir = self.dirs.media_cache_dir();
        let target = media_path(&dir, "status", &id, &mime, None);
        let commands = self.commands.clone();
        let events = self.events.clone();
        let waker = self.waker.clone();
        tokio::spawn(async move {
            let result = with_attachment_deadline(
                deadline,
                download_attachment(&client, downloadable.as_ref(), &dir, &target, limit),
            )
            .await;
            match result {
                Ok(path) => {
                    let _ = commands.send(Command::StatusMediaDownloaded { id, path, save_as });
                }
                Err(error) => {
                    let _ = events.send(Event::StatusMediaFailed { id, error });
                    waker.wake();
                }
            }
        });
    }

    pub(super) fn status_media_downloaded(
        &self,
        id: String,
        path: PathBuf,
        save_as: Option<String>,
    ) {
        match self.archive.put_status_media_path(&id, &path) {
            Ok(Some(item)) => self.emit(Event::StatusUpserted(item)),
            Ok(None) => {}
            Err(error) => {
                self.emit(Event::StatusMediaFailed {
                    id: id.clone(),
                    error: error.to_string(),
                });
                return;
            }
        }
        if let Some(name) = save_as {
            save_status_file_dialog(path, name, self.events.clone(), self.waker.clone());
        }
    }

    pub(super) fn reply_to_status(&mut self, sender: ChatId, status_id: String, text: String) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let chat = self.canonical_str(&sender);
        if chat.is_empty() || self.blocklist.contains(&chat) {
            self.emit(Event::Error("Could not send reply".to_owned()));
            return;
        }
        let (Some(client), Some(jid)) = (self.connected_client(), Self::jid_of(&chat)) else {
            self.emit(Event::Error("Not connected to WhatsApp".to_owned()));
            return;
        };
        let Ok(Some(status)) = self.archive.status(&status_id) else {
            self.emit(Event::Error("That status is no longer available".to_owned()));
            return;
        };
        let raw = self.archive.status_raw(&status_id).ok().flatten();
        let Some((context, shown)) = build_status_reply_context(
            &status,
            raw.as_deref(),
            &jid,
            self.name_for(&status.sender),
        ) else {
            self.emit(Event::Error("Could not send reply".to_owned()));
            return;
        };
        self.ensure_chat(&chat, status.sender_name.as_deref());
        let mut message = outgoing_text(trimmed.clone(), Some(context), &[]);
        let expiration = self.apply_ephemeral(&chat, &mut message);
        let id = client.generate_message_id().into_string();
        let row = Message {
            id: id.clone(),
            chat: chat.clone(),
            sender: self.me(),
            sender_name: None,
            from_me: true,
            timestamp: crate::util::now(),
            content: Content::Text {
                text: trimmed,
                preview: None,
            },
            status: Delivery::Pending,
            delivered_at: None,
            read_at: None,
            quoted: Some(shown),
            reactions: Vec::new(),
            history_order: None,
            edited: false,
            mentions: Vec::new(),
            forwarded: false,
            thumbnail: None,
        };
        self.store_message(row, Some(message.encode_to_vec()), None);
        tokio::spawn(send_outgoing(
            client,
            self.commands.clone(),
            chat,
            jid,
            id,
            message,
            expiration,
            None,
        ));
        self.emit(Event::Info("Reply sent".to_owned()));
    }
}

pub(super) fn build_status_reply_context(
    status: &StatusItem,
    raw: Option<&[u8]>,
    target_jid: &Jid,
    known_sender_name: Option<String>,
) -> Option<(wa::ContextInfo, Quoted)> {
    let sender_jid = Worker::jid_of(&status.sender).or_else(|| Some(target_jid.clone()))?;
    let original = raw
        .and_then(|bytes| wa::Message::decode_from_slice(bytes).ok())
        .unwrap_or_else(|| wa::Message::text(status.content.summary()));
    let mut context = whatsapp_rust::wacore::proto_helpers::build_quote_context_with_info(
        status.id.clone(),
        &sender_jid,
        &Jid::status_broadcast(),
        target_jid,
        &original,
    );
    silence_everyone(&mut context);
    let shown = Quoted {
        id: status.id.clone(),
        sender: status.sender.clone(),
        sender_name: if status.from_me {
            Some("You".to_owned())
        } else {
            status.sender_name.clone().or(known_sender_name)
        },
        labelled: Some(status.content.labelled()),
        summary: status.content.summary(),
        chat: Some("status@broadcast".to_owned()),
        mentions: Vec::new(),
    };
    Some((context, shown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::prelude::MessageField;
    use whatsapp_rust::wacore::types::message::MessageSource;

    fn status_info(id: &str, sender: &str, timestamp: i64, from_me: bool) -> MessageInfo {
        MessageInfo {
            id: id.into(),
            source: MessageSource {
                chat: Jid::status_broadcast(),
                sender: sender.parse().unwrap(),
                is_from_me: from_me,
                ..Default::default()
            },
            push_name: if from_me { "".into() } else { "Ada".into() },
            timestamp: whatsapp_rust::wacore::time::from_secs(timestamp).unwrap(),
            ..Default::default()
        }
    }

    #[test]
    fn ingest_status_stores_text_and_handles_revoke_and_expiry() {
        let (mut worker, events, _inbox, _wa) = super::super::receipt_tests::worker();
        let now = crate::util::now();
        let sender = "15550002222@s.whatsapp.net";

        let mut text_msg = wa::Message::default();
        text_msg.extended_text_message = MessageField::some({
            let mut ext = wa::message::ExtendedTextMessage::default();
            ext.text = Some("Estado de prueba".to_owned());
            ext.background_argb = Some(0xFF1E6E4F);
            ext
        });
        worker.ingest(&Arc::new(text_msg), &status_info("st-text", sender, now - 60, false));

        // Expired status (> 24h) is ignored.
        let mut old_msg = wa::Message::default();
        old_msg.conversation = Some("Caducado".to_owned());
        worker.ingest(
            &Arc::new(old_msg),
            &status_info("st-old", sender, now - STATUS_TTL_SECS - 60, false),
        );

        let recent = worker.load_recent_statuses();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, "st-text");
        assert_eq!(recent[0].background_argb, Some(0xFF1E6E4F));
        assert_eq!(recent[0].sender, sender);
        assert!(!recent[0].viewed);

        // Revoking removes it and emits Event::StatusDeleted.
        let mut revoke = wa::Message::default();
        revoke.protocol_message = MessageField::some({
            let mut proto = wa::message::ProtocolMessage::default();
            proto.r#type = Some(wa::message::protocol_message::Type::REVOKE);
            proto.key = MessageField::some({
                let mut key = wa::MessageKey::default();
                key.id = Some("st-text".to_owned());
                key
            });
            proto
        });
        worker.ingest(&Arc::new(revoke), &status_info("st-revoke", sender, now - 10, false));
        assert!(worker.load_recent_statuses().is_empty());

        let emitted: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(emitted.iter().any(|ev| matches!(ev, Event::StatusUpserted(item) if item.id == "st-text")));
        assert!(emitted.iter().any(|ev| matches!(ev, Event::StatusDeleted(id) if id == "st-text")));
    }

    #[test]
    fn parse_history_statuses_filters_active_supported_entries() {
        let now = 2_000_000;
        let fresh = {
            let mut info = wa::WebMessageInfo::default();
            info.key = MessageField::some({
                let mut k = wa::MessageKey::default();
                k.id = Some("hist-st-1".to_owned());
                k.remote_jid = Some("status@broadcast".to_owned());
                k.participant = Some("15550003333@s.whatsapp.net".to_owned());
                k.from_me = Some(false);
                k
            });
            info.message_timestamp = Some((now - 120) as u64);
            info.push_name = Some("Ben".to_owned());
            info.message = MessageField::some({
                let mut msg = wa::Message::default();
                msg.image_message = MessageField::some({
                    let mut img = wa::message::ImageMessage::default();
                    img.mimetype = Some("image/jpeg".to_owned());
                    img.caption = Some("Foto".to_owned());
                    img.jpeg_thumbnail = Some(vec![7, 8, 9]);
                    img
                });
                msg
            });
            info
        };
        let expired = {
            let mut info = wa::WebMessageInfo::default();
            info.key = MessageField::some({
                let mut k = wa::MessageKey::default();
                k.id = Some("hist-st-old".to_owned());
                k.from_me = Some(false);
                k
            });
            info.message_timestamp = Some((now - STATUS_TTL_SECS - 10) as u64);
            info.message = MessageField::some({
                let mut msg = wa::Message::default();
                msg.conversation = Some("Old".to_owned());
                msg
            });
            info
        };
        let parsed = parse_history_statuses(&[fresh, expired], now);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "hist-st-1");
        assert_eq!(parsed[0].sender.as_deref(), Some("15550003333@s.whatsapp.net"));
        assert_eq!(parsed[0].thumbnail.as_deref(), Some([7u8, 8, 9].as_slice()));
    }

    #[test]
    fn build_status_reply_context_quotes_status_broadcast_into_direct_chat() {
        let sender = "15550004444@s.whatsapp.net";
        let status = StatusItem {
            id: "st-reply-target".to_owned(),
            sender: sender.to_owned(),
            sender_name: Some("Clara".to_owned()),
            from_me: false,
            timestamp: 1_700_000_000,
            content: Content::text("Hola estado"),
            background_argb: None,
            thumbnail: None,
            viewed: true,
        };
        let mut original = wa::Message::default();
        original.conversation = Some("Hola estado".to_owned());
        let raw = original.encode_to_vec();
        let target_jid: Jid = sender.parse().unwrap();

        let (context, shown) =
            build_status_reply_context(&status, Some(&raw), &target_jid, Some("Clara".to_owned()))
                .expect("status reply context");

        assert_eq!(context.stanza_id.as_deref(), Some("st-reply-target"));
        assert_eq!(context.remote_jid.as_deref(), Some("status@broadcast"));
        assert_eq!(context.participant.as_deref(), Some(sender));
        assert_eq!(
            context
                .quoted_message
                .as_option()
                .and_then(|msg| msg.conversation.as_deref()),
            Some("Hola estado")
        );
        assert_eq!(shown.chat.as_deref(), Some("status@broadcast"));
        assert_eq!(shown.id, "st-reply-target");
        assert_eq!(shown.sender_name.as_deref(), Some("Clara"));
    }
}
