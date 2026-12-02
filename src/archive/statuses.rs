//! Local SQLite persistence for WhatsApp Status updates (`status@broadcast`).

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};

use super::{Archive, Result};
use crate::model::{Content, MediaState, StatusItem};

fn status_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StatusItem> {
    let content_json: String = row.get(5)?;
    let content: Content = serde_json::from_str(&content_json).unwrap_or(Content::Unsupported {
        what: "unreadable".into(),
    });
    let bg: Option<i64> = row.get(6)?;
    Ok(StatusItem {
        id: row.get(0)?,
        sender: row.get(1)?,
        sender_name: row.get(2)?,
        from_me: row.get::<_, i64>(3)? != 0,
        timestamp: row.get(4)?,
        content,
        background_argb: bg.and_then(|value| u32::try_from(value).ok()),
        thumbnail: row.get(7)?,
        viewed: row.get::<_, i64>(8)? != 0,
    })
}

impl Archive {
    /// Stores or updates a status update while preserving any previously marked
    /// `viewed` flag and any already-downloaded local media path.
    pub fn upsert_status(&self, item: &StatusItem, raw: &[u8]) -> Result<()> {
        let mut content = item.content.clone();
        if content.media().is_some_and(|media| media.path.is_none())
            && let Ok(Some(existing)) = self.status(&item.id)
            && let Some(existing_path) = existing.content.media().and_then(|media| media.path.clone())
            && let Some(media) = content.media_mut()
        {
            media.path = Some(existing_path);
        }
        let json = serde_json::to_string(&content).map_err(|error| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
        })?;
        let bg = item.background_argb.map(i64::from);
        self.connection.execute(
            "INSERT INTO statuses (id, sender, sender_name, from_me, timestamp, content, background_argb, thumbnail, raw, viewed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                sender = excluded.sender,
                sender_name = COALESCE(excluded.sender_name, statuses.sender_name),
                from_me = excluded.from_me,
                timestamp = excluded.timestamp,
                content = excluded.content,
                background_argb = COALESCE(excluded.background_argb, statuses.background_argb),
                thumbnail = COALESCE(excluded.thumbnail, statuses.thumbnail),
                raw = CASE WHEN length(excluded.raw) > 0 THEN excluded.raw ELSE statuses.raw END,
                viewed = MAX(statuses.viewed, excluded.viewed)",
            params![
                item.id,
                item.sender,
                item.sender_name,
                i64::from(item.from_me),
                item.timestamp,
                json,
                bg,
                item.thumbnail,
                raw,
                i64::from(item.viewed),
            ],
        )?;
        Ok(())
    }

    /// Reads one status update by id.
    pub fn status(&self, id: &str) -> Result<Option<StatusItem>> {
        self.connection
            .query_row(
                "SELECT id, sender, sender_name, from_me, timestamp, content, background_argb, thumbnail, viewed
                 FROM statuses WHERE id = ?1",
                params![id],
                status_from_row,
            )
            .optional()
    }

    /// Returns the stored raw protobuf bytes for a status update.
    pub fn status_raw(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let raw: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT raw FROM statuses WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.filter(|bytes| !bytes.is_empty()))
    }

    /// Marks one status update viewed locally. Returns whether a row transitioned from unviewed.
    pub fn mark_status_viewed(&self, id: &str) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE statuses SET viewed = 1 WHERE id = ?1 AND viewed = 0",
            params![id],
        )?;
        Ok(changed > 0)
    }

    /// Records a downloaded local media path on a status update and returns the updated item.
    pub fn put_status_media_path(&self, id: &str, path: &Path) -> Result<Option<StatusItem>> {
        let Some(mut item) = self.status(id)? else {
            return Ok(None);
        };
        if let Some(media) = item.content.media_mut() {
            media.path = Some(path.to_path_buf());
            media.state = MediaState::Idle;
        }
        let json = serde_json::to_string(&item.content).map_err(|error| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(error))
        })?;
        self.connection.execute(
            "UPDATE statuses SET content = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(Some(item))
    }

    /// Deletes a revoked status update and returns any cached media file path it referenced.
    pub fn delete_status(&self, id: &str) -> Result<Option<PathBuf>> {
        let path = self
            .status(id)?
            .and_then(|item| item.content.media().and_then(|media| media.path.clone()));
        self.connection
            .execute("DELETE FROM statuses WHERE id = ?1", params![id])?;
        Ok(path)
    }

    /// Lists all statuses posted on or after `since_ts`, oldest first.
    pub fn recent_statuses(&self, since_ts: i64) -> Result<Vec<StatusItem>> {
        let mut statement = self.connection.prepare(
            "SELECT id, sender, sender_name, from_me, timestamp, content, background_argb, thumbnail, viewed
             FROM statuses WHERE timestamp >= ?1 ORDER BY timestamp ASC, id ASC",
        )?;
        let rows = statement.query_map(params![since_ts], status_from_row)?;
        rows.collect()
    }

    /// Deletes statuses older than `before_ts` and returns any cached local media paths they held.
    pub fn prune_expired_statuses(&self, before_ts: i64) -> Result<Vec<PathBuf>> {
        let mut statement = self.connection.prepare(
            "SELECT id, sender, sender_name, from_me, timestamp, content, background_argb, thumbnail, viewed
             FROM statuses WHERE timestamp < ?1",
        )?;
        let rows: Vec<StatusItem> = statement
            .query_map(params![before_ts], status_from_row)?
            .collect::<Result<_>>()?;
        let paths: Vec<PathBuf> = rows
            .into_iter()
            .filter_map(|item| item.content.media().and_then(|media| media.path.clone()))
            .collect();
        self.connection
            .execute("DELETE FROM statuses WHERE timestamp < ?1", params![before_ts])?;
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Media, MediaState};

    fn text_status(id: &str, sender: &str, timestamp: i64, viewed: bool) -> StatusItem {
        StatusItem {
            id: id.to_owned(),
            sender: sender.to_owned(),
            sender_name: Some("Ada".to_owned()),
            from_me: false,
            timestamp,
            content: Content::text("Hola mundo"),
            background_argb: Some(0xFF1E6E4F),
            thumbnail: None,
            viewed,
        }
    }

    fn image_status(id: &str, sender: &str, timestamp: i64) -> StatusItem {
        StatusItem {
            id: id.to_owned(),
            sender: sender.to_owned(),
            sender_name: Some("Ada".to_owned()),
            from_me: false,
            timestamp,
            content: Content::Image {
                caption: Some("Atardecer".to_owned()),
                media: Media {
                    mime: "image/jpeg".to_owned(),
                    size: 1234,
                    width: Some(1080),
                    height: Some(1920),
                    album: None,
                    path: None,
                    state: MediaState::Idle,
                },
                motion: None,
            },
            background_argb: None,
            thumbnail: Some(vec![1, 2, 3]),
            viewed: false,
        }
    }

    #[test]
    fn upsert_preserves_viewed_and_media_path_on_reingest() {
        let archive = Archive::in_memory().unwrap();
        let item = image_status("st-1", "111@s.whatsapp.net", 10_000);
        archive.upsert_status(&item, b"raw-bytes").unwrap();
        assert!(archive.mark_status_viewed("st-1").unwrap());
        assert!(!archive.mark_status_viewed("st-1").unwrap());

        let local = PathBuf::from("/tmp/status/st-1.jpg");
        let updated = archive.put_status_media_path("st-1", &local).unwrap().unwrap();
        assert_eq!(updated.content.media().unwrap().path.as_deref(), Some(local.as_path()));

        // Re-ingesting from history sync (viewed=false, path=None) must preserve both.
        archive.upsert_status(&item, b"").unwrap();
        let kept = archive.status("st-1").unwrap().unwrap();
        assert!(kept.viewed);
        assert_eq!(kept.content.media().unwrap().path.as_deref(), Some(local.as_path()));
        assert_eq!(archive.status_raw("st-1").unwrap().as_deref(), Some(b"raw-bytes".as_slice()));
    }

    #[test]
    fn recent_prune_and_delete_return_media_paths() {
        let archive = Archive::in_memory().unwrap();
        archive
            .upsert_status(&text_status("old", "111@s.whatsapp.net", 100, false), b"")
            .unwrap();
        let mut old_img = image_status("old-img", "111@s.whatsapp.net", 200);
        if let Some(media) = old_img.content.media_mut() {
            media.path = Some(PathBuf::from("/tmp/old.jpg"));
        }
        archive.upsert_status(&old_img, b"raw").unwrap();
        archive
            .upsert_status(&text_status("fresh", "222@s.whatsapp.net", 5_000, false), b"")
            .unwrap();

        let pruned = archive.prune_expired_statuses(1_000).unwrap();
        assert_eq!(pruned, vec![PathBuf::from("/tmp/old.jpg")]);
        let recent = archive.recent_statuses(1_000).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, "fresh");

        let removed_path = archive.delete_status("fresh").unwrap();
        assert_eq!(removed_path, None);
        assert!(archive.recent_statuses(0).unwrap().is_empty());
    }
}
