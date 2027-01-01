//! Cached message translations, kept in the encrypted archive so a
//! message is sent to a translation service only once per language.

use rusqlite::params;

use super::{Archive, Result};
use crate::translate::Translated;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS message_translations (
    chat TEXT NOT NULL,
    id TEXT NOT NULL,
    target TEXT NOT NULL,
    text TEXT NOT NULL,
    source TEXT,
    PRIMARY KEY (chat, id, target)
);
CREATE TRIGGER IF NOT EXISTS delete_message_translations AFTER DELETE ON messages BEGIN
    DELETE FROM message_translations WHERE chat = OLD.chat AND id = OLD.id;
END;
CREATE TABLE IF NOT EXISTS message_transcripts (
    chat TEXT NOT NULL,
    id TEXT NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (chat, id)
);
CREATE TRIGGER IF NOT EXISTS delete_message_transcripts AFTER DELETE ON messages BEGIN
    DELETE FROM message_transcripts WHERE chat = OLD.chat AND id = OLD.id;
END;
";

impl Archive {
    /// The cached translation of one message into `target`, if made before.
    pub fn translation(&self, chat: &str, id: &str, target: &str) -> Result<Option<Translated>> {
        let mut statement = self.connection.prepare(
            "SELECT text, source FROM message_translations
             WHERE chat = ?1 AND id = ?2 AND target = ?3",
        )?;
        let mut rows = statement.query(params![chat, id, target])?;
        match rows.next()? {
            Some(row) => Ok(Some(Translated {
                text: row.get(0)?,
                source: row.get(1)?,
            })),
            None => Ok(None),
        }
    }

    /// Every cached translation in a chat, as (message id, target, words).
    pub fn translations(&self, chat: &str) -> Result<Vec<(String, String, Translated)>> {
        let mut statement = self.connection.prepare(
            "SELECT id, target, text, source FROM message_translations
             WHERE chat = ?1",
        )?;
        let rows = statement.query_map(params![chat], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                Translated {
                    text: row.get(2)?,
                    source: row.get(3)?,
                },
            ))
        })?;
        rows.collect()
    }

    /// Caches a translation just made.
    pub fn put_translation(
        &self,
        chat: &str,
        id: &str,
        target: &str,
        done: &Translated,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO message_translations (chat, id, target, text, source)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (chat, id, target) DO UPDATE SET
                 text = excluded.text, source = excluded.source",
            params![chat, id, target, done.text, done.source],
        )?;
        Ok(())
    }

    /// The cached transcript of one voice note, if made before.
    pub fn transcript(&self, chat: &str, id: &str) -> Result<Option<Translated>> {
        let mut statement = self
            .connection
            .prepare("SELECT text FROM message_transcripts WHERE chat = ?1 AND id = ?2")?;
        let mut rows = statement.query(params![chat, id])?;
        match rows.next()? {
            Some(row) => Ok(Some(Translated {
                text: row.get(0)?,
                source: None,
            })),
            None => Ok(None),
        }
    }

    /// Every cached transcript in a chat, by message id.
    pub fn transcripts(&self, chat: &str) -> Result<Vec<(String, Translated)>> {
        let mut statement = self
            .connection
            .prepare("SELECT id, text FROM message_transcripts WHERE chat = ?1")?;
        let rows = statement.query_map(params![chat], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Translated {
                    text: row.get(1)?,
                    source: None,
                },
            ))
        })?;
        rows.collect()
    }

    /// Caches a transcript just made.
    pub fn put_transcript(&self, chat: &str, id: &str, done: &Translated) -> Result<()> {
        self.connection.execute(
            "INSERT INTO message_transcripts (chat, id, text) VALUES (?1, ?2, ?3)
             ON CONFLICT (chat, id) DO UPDATE SET text = excluded.text",
            params![chat, id, done.text],
        )?;
        Ok(())
    }
}
