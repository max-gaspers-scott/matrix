//! SQLite state. All ids are stored as TEXT.

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::str::FromStr;
use uuid::Uuid;

#[derive(Clone)]
pub struct Db(SqlitePool);

#[derive(Clone, Debug)]
pub struct Chat {
    pub chat_id: Uuid,
    pub room_id: String,
    pub network: String,
    pub owner: String,
    /// ms since epoch; Matrix events older than this are pre-existing history.
    pub created_at: i64,
    /// The initial copy hasn't run yet (live messages wait for it).
    pub copy_pending: bool,
}

fn chat_from_row(r: sqlx::sqlite::SqliteRow) -> Option<Chat> {
    Some(Chat {
        chat_id: Uuid::parse_str(r.get::<&str, _>("chat_id")).ok()?,
        room_id: r.get("room_id"),
        network: r.get("network"),
        owner: r.get("owner"),
        created_at: r.get("created_at"),
        copy_pending: r.get::<Option<i64>, _>("copy_after").is_some(),
    })
}

/// A bridged message an edit can be applied to (see `Db::edit_target`).
#[derive(Clone, Debug)]
pub struct EditTarget {
    pub message_id: Uuid,
    pub chat_id: Uuid,
    /// Matrix sender of the original; None for rows from before edits.
    pub sender: Option<String>,
    /// e.g. `(Nov 12) Mom: `; None for rows from before edits.
    pub prefix: Option<String>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Db {
    pub async fn open(url: &str) -> Result<Self, sqlx::Error> {
        if let Some(path) = url.strip_prefix("sqlite://")
            && let Some(dir) = std::path::Path::new(path).parent()
        {
            let _ = std::fs::create_dir_all(dir);
        }
        let opts = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(opts)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self(pool))
    }

    // ------------------------------------------------------------ users
    pub async fn upsert_user(&self, bc_user: &str, matrix_user: &str) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO users (bc_user, matrix_user) VALUES (?, ?)
             ON CONFLICT(bc_user) DO UPDATE SET matrix_user = excluded.matrix_user",
        )
        .bind(bc_user)
        .bind(matrix_user)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    pub async fn users(&self) -> sqlx::Result<Vec<(String, String)>> {
        let rows = sqlx::query("SELECT bc_user, matrix_user FROM users")
            .fetch_all(&self.0)
            .await?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    /// The Bens Chat user whose puppet is `matrix_user`.
    pub async fn user_by_matrix(&self, matrix_user: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar("SELECT bc_user FROM users WHERE matrix_user = ?")
            .bind(matrix_user)
            .fetch_optional(&self.0)
            .await
    }

    // ------------------------------------------------------------ chats
    /// Store a mapping. `owner_added`: the owner is already a participant.
    /// `copy_after`: when the initial copy is due (None = no initial copy).
    pub async fn insert_chat(
        &self,
        c: &Chat,
        owner_added: bool,
        copy_after: Option<i64>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO chats (chat_id, room_id, network, owner, created_at, owner_added, copy_after)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(c.chat_id.to_string())
        .bind(&c.room_id)
        .bind(&c.network)
        .bind(&c.owner)
        .bind(c.created_at)
        .bind(owner_added)
        .bind(copy_after)
        .execute(&self.0)
        .await?;
        // the root message belongs to its own chat
        self.record_message(c.chat_id, c.chat_id, None).await
    }

    pub async fn delete_chat(&self, chat_id: Uuid) -> sqlx::Result<bool> {
        let id = chat_id.to_string();
        sqlx::query("DELETE FROM messages WHERE chat_id = ?")
            .bind(&id)
            .execute(&self.0)
            .await?;
        let r = sqlx::query("DELETE FROM chats WHERE chat_id = ?")
            .bind(&id)
            .execute(&self.0)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn chats(&self) -> sqlx::Result<Vec<Chat>> {
        let rows = sqlx::query("SELECT * FROM chats")
            .fetch_all(&self.0)
            .await?;
        Ok(rows.into_iter().filter_map(chat_from_row).collect())
    }

    pub async fn chat_by_id(&self, chat_id: Uuid) -> sqlx::Result<Option<Chat>> {
        let r = sqlx::query("SELECT * FROM chats WHERE chat_id = ?")
            .bind(chat_id.to_string())
            .fetch_optional(&self.0)
            .await?;
        Ok(r.and_then(chat_from_row))
    }

    pub async fn set_owner_added(&self, chat_id: Uuid) -> sqlx::Result<()> {
        sqlx::query("UPDATE chats SET owner_added = 1 WHERE chat_id = ?")
            .bind(chat_id.to_string())
            .execute(&self.0)
            .await?;
        Ok(())
    }

    pub async fn chats_missing_owner(&self) -> sqlx::Result<Vec<Chat>> {
        let rows = sqlx::query("SELECT * FROM chats WHERE owner_added = 0")
            .fetch_all(&self.0)
            .await?;
        Ok(rows.into_iter().filter_map(chat_from_row).collect())
    }

    /// When the next initial copy is due (ms), if any.
    pub async fn next_copy_due(&self) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar("SELECT MIN(copy_after) FROM chats")
            .fetch_one(&self.0)
            .await
    }

    /// Chats whose initial copy is due at `now` (ms), with the attempt count.
    pub async fn due_copies(&self, now: i64) -> sqlx::Result<Vec<(Chat, i64)>> {
        let rows = sqlx::query(
            "SELECT * FROM chats WHERE copy_after IS NOT NULL AND copy_after <= ? ORDER BY copy_after",
        )
        .bind(now)
        .fetch_all(&self.0)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let attempts: i64 = r.get("copy_attempts");
                chat_from_row(r).map(|c| (c, attempts))
            })
            .collect())
    }

    /// Mark the initial copy done (`retry_at` None) or reschedule it.
    pub async fn finish_copy(&self, chat_id: Uuid, retry_at: Option<i64>) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE chats SET copy_after = ?, copy_attempts = copy_attempts + 1 WHERE chat_id = ?",
        )
        .bind(retry_at)
        .bind(chat_id.to_string())
        .execute(&self.0)
        .await?;
        Ok(())
    }

    // ------------------------------------------------------------ ignored rooms
    pub async fn ignore_room(&self, room_id: &str, reason: &str) -> sqlx::Result<()> {
        sqlx::query("INSERT OR REPLACE INTO ignored_rooms (room_id, reason) VALUES (?, ?)")
            .bind(room_id)
            .bind(reason)
            .execute(&self.0)
            .await?;
        Ok(())
    }

    pub async fn unignore_room(&self, room_id: &str) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM ignored_rooms WHERE room_id = ?")
            .bind(room_id)
            .execute(&self.0)
            .await?;
        Ok(())
    }

    pub async fn room_ignored(&self, room_id: &str) -> sqlx::Result<bool> {
        let r: Option<i64> = sqlx::query_scalar("SELECT 1 FROM ignored_rooms WHERE room_id = ?")
            .bind(room_id)
            .fetch_optional(&self.0)
            .await?;
        Ok(r.is_some())
    }

    pub async fn chat_by_room(&self, room_id: &str) -> sqlx::Result<Option<Chat>> {
        let r = sqlx::query("SELECT * FROM chats WHERE room_id = ?")
            .bind(room_id)
            .fetch_optional(&self.0)
            .await?;
        Ok(r.and_then(chat_from_row))
    }

    // ------------------------------------------------------------ messages
    /// Remember that `message_id` belongs to `chat_id` (and optionally which
    /// Matrix event it was bridged to/from). Never overwrites a known event id.
    pub async fn record_message(
        &self,
        message_id: Uuid,
        chat_id: Uuid,
        event_id: Option<&str>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO messages (bc_message_id, chat_id, event_id) VALUES (?, ?, ?)
             ON CONFLICT(bc_message_id) DO UPDATE
               SET event_id = COALESCE(messages.event_id, excluded.event_id)",
        )
        .bind(message_id.to_string())
        .bind(chat_id.to_string())
        .bind(event_id)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// Record a message the bridge posted for a Matrix event, with what an
    /// edit needs to rebuild it: the Matrix sender and the text put before
    /// the body (e.g. `(Nov 12) Mom: `).
    pub async fn record_incoming(
        &self,
        message_id: Uuid,
        chat_id: Uuid,
        event_id: &str,
        sender: &str,
        prefix: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO messages (bc_message_id, chat_id, event_id, sender, prefix)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(bc_message_id) DO UPDATE
               SET event_id = COALESCE(messages.event_id, excluded.event_id),
                   sender = COALESCE(messages.sender, excluded.sender),
                   prefix = COALESCE(messages.prefix, excluded.prefix)",
        )
        .bind(message_id.to_string())
        .bind(chat_id.to_string())
        .bind(event_id)
        .bind(sender)
        .bind(prefix)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// The Bens Chat message a Matrix event was bridged to, for editing it.
    pub async fn edit_target(&self, event_id: &str) -> sqlx::Result<Option<EditTarget>> {
        let r = sqlx::query(
            "SELECT bc_message_id, chat_id, sender, prefix FROM messages WHERE event_id = ?",
        )
        .bind(event_id)
        .fetch_optional(&self.0)
        .await?;
        Ok(r.and_then(|r| {
            Some(EditTarget {
                message_id: Uuid::parse_str(r.get::<&str, _>("bc_message_id")).ok()?,
                chat_id: Uuid::parse_str(r.get::<&str, _>("chat_id")).ok()?,
                sender: r.get("sender"),
                prefix: r.get("prefix"),
            })
        }))
    }

    /// The newest `limit` messages bridged from Matrix `sender` that have a
    /// prefix: (message id, chat id, prefix).
    pub async fn prefixes_of_sender(
        &self,
        sender: &str,
        limit: i64,
    ) -> sqlx::Result<Vec<(Uuid, Uuid, String)>> {
        let rows = sqlx::query(
            "SELECT bc_message_id, chat_id, prefix FROM messages
             WHERE sender = ? AND prefix IS NOT NULL ORDER BY rowid DESC LIMIT ?",
        )
        .bind(sender)
        .bind(limit)
        .fetch_all(&self.0)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some((
                    Uuid::parse_str(r.get::<&str, _>("bc_message_id")).ok()?,
                    Uuid::parse_str(r.get::<&str, _>("chat_id")).ok()?,
                    r.get("prefix"),
                ))
            })
            .collect())
    }

    pub async fn set_prefix(&self, message_id: Uuid, prefix: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE messages SET prefix = ? WHERE bc_message_id = ?")
            .bind(prefix)
            .bind(message_id.to_string())
            .execute(&self.0)
            .await?;
        Ok(())
    }

    pub async fn chat_of_message(&self, message_id: Uuid) -> sqlx::Result<Option<Uuid>> {
        let r: Option<String> =
            sqlx::query_scalar("SELECT chat_id FROM messages WHERE bc_message_id = ?")
                .bind(message_id.to_string())
                .fetch_optional(&self.0)
                .await?;
        Ok(r.and_then(|s| Uuid::parse_str(&s).ok()))
    }

    pub async fn message_bridged(&self, message_id: Uuid) -> sqlx::Result<bool> {
        let r: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM messages WHERE bc_message_id = ? AND event_id IS NOT NULL",
        )
        .bind(message_id.to_string())
        .fetch_optional(&self.0)
        .await?;
        Ok(r.is_some())
    }

    pub async fn event_seen(&self, event_id: &str) -> sqlx::Result<bool> {
        let r: Option<i64> = sqlx::query_scalar("SELECT 1 FROM messages WHERE event_id = ?")
            .bind(event_id)
            .fetch_optional(&self.0)
            .await?;
        Ok(r.is_some())
    }

    // ------------------------------------------------------------ txns
    /// Returns false if this transaction was already processed.
    pub async fn claim_txn(&self, txn_id: &str) -> sqlx::Result<bool> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let r = sqlx::query("INSERT OR IGNORE INTO txns (txn_id, received_at) VALUES (?, ?)")
            .bind(txn_id)
            .bind(now)
            .execute(&self.0)
            .await?;
        // keep the table small: homeservers only retry recent transactions
        sqlx::query("DELETE FROM txns WHERE received_at < ?")
            .bind(now - 7 * 24 * 3600)
            .execute(&self.0)
            .await?;
        Ok(r.rows_affected() == 1)
    }
}
