//! The media catalog: a per-account, metadata-only persistence layer.
//!
//! A [`Catalog`] owns a single SQLite database. The caller is responsible for
//! giving each account its own database path; the catalog itself stores no
//! credentials or media bytes, only refs and organization.

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::ids::{CollectionId, FolderId};
use crate::kind::{CollectionKind, FolderKind};
use crate::model::{Collection, Folder, StickerEntry, TelegramMessageSource};
use crate::refs::{AnimationRef, PackRef, StickerRef};

/// The schema version this library understands.
const SCHEMA_VERSION: i64 = 3;

const SCHEMA_V1: &str = r#"
CREATE TABLE folders (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    kind      TEXT NOT NULL CHECK (kind IN ('gif','sticker')),
    name      TEXT NOT NULL,
    parent_id INTEGER REFERENCES folders(id) ON DELETE CASCADE,
    CHECK (parent_id IS NULL OR parent_id <> id)
);
CREATE INDEX idx_folders_parent ON folders(parent_id);

CREATE TABLE gifs (
    id      INTEGER PRIMARY KEY,
    ref_key TEXT NOT NULL UNIQUE CHECK (length(ref_key) > 0)
);

CREATE TABLE folder_gifs (
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    gif_id    INTEGER NOT NULL REFERENCES gifs(id) ON DELETE CASCADE,
    PRIMARY KEY (folder_id, gif_id)
);

CREATE TABLE collections (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    kind    TEXT NOT NULL CHECK (kind IN ('source','local')),
    ref_key TEXT CHECK (ref_key IS NULL OR length(ref_key) > 0),
    name    TEXT NOT NULL,
    CHECK ( (kind = 'source' AND ref_key IS NOT NULL)
         OR (kind = 'local'  AND ref_key IS NULL) )
);
CREATE UNIQUE INDEX idx_collections_source_ref ON collections(ref_key) WHERE kind = 'source';

CREATE TABLE folder_collections (
    folder_id     INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    PRIMARY KEY (folder_id, collection_id)
);

CREATE TABLE stickers (
    collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    ref_key       TEXT NOT NULL CHECK (length(ref_key) > 0),
    position      INTEGER NOT NULL,
    hidden        INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0,1)),
    PRIMARY KEY (collection_id, ref_key)
);
CREATE INDEX idx_stickers_position ON stickers(collection_id, position);

-- Integrity backstops. The library validates all of these before writing, so
-- these triggers only fire if a future code path bypasses validation.
CREATE TRIGGER trg_folders_parent_kind
BEFORE INSERT ON folders
FOR EACH ROW
WHEN NEW.parent_id IS NOT NULL
    AND (SELECT kind FROM folders WHERE id = NEW.parent_id) <> NEW.kind
BEGIN
    SELECT RAISE(ABORT, 'folder parent kind mismatch');
END;

CREATE TRIGGER trg_folders_update_parent_kind
BEFORE UPDATE OF parent_id, kind ON folders
FOR EACH ROW
WHEN NEW.parent_id IS NOT NULL
    AND (SELECT kind FROM folders WHERE id = NEW.parent_id) <> NEW.kind
BEGIN
    SELECT RAISE(ABORT, 'folder parent kind mismatch');
END;

CREATE TRIGGER trg_folder_gifs_kind
BEFORE INSERT ON folder_gifs
FOR EACH ROW
WHEN (SELECT kind FROM folders WHERE id = NEW.folder_id) <> 'gif'
BEGIN
    SELECT RAISE(ABORT, 'gif in non-gif folder');
END;

CREATE TRIGGER trg_folder_collections_kind
BEFORE INSERT ON folder_collections
FOR EACH ROW
WHEN (SELECT kind FROM folders WHERE id = NEW.folder_id) <> 'sticker'
BEGIN
    SELECT RAISE(ABORT, 'collection in non-sticker folder');
END;
"#;

/// v2 additions: direct (root) membership for both media kinds and direct
/// sticker-folder membership. The library root is a view over these tables, not
/// a user-visible folder row, and individual sticker refs are held directly (a
/// sticker ref is registered in `sticker_refs` so folder/root membership can use
/// a real foreign key).
const SCHEMA_V2_ADD: &str = r#"
CREATE TABLE sticker_refs (
    ref_key TEXT PRIMARY KEY CHECK (length(ref_key) > 0)
);

CREATE TABLE gif_root_members (
    gif_id INTEGER PRIMARY KEY REFERENCES gifs(id) ON DELETE CASCADE
);

CREATE TABLE sticker_root_members (
    ref_key TEXT PRIMARY KEY REFERENCES sticker_refs(ref_key) ON DELETE CASCADE
);

CREATE TABLE folder_stickers (
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    ref_key   TEXT NOT NULL REFERENCES sticker_refs(ref_key) ON DELETE CASCADE,
    PRIMARY KEY (folder_id, ref_key)
);
CREATE INDEX idx_folder_stickers_folder ON folder_stickers(folder_id);

-- New v2 memberships must also respect folder kind, like the existing backstops.
CREATE TRIGGER trg_folder_stickers_kind
BEFORE INSERT ON folder_stickers
FOR EACH ROW
WHEN (SELECT kind FROM folders WHERE id = NEW.folder_id) <> 'sticker'
BEGIN
    SELECT RAISE(ABORT, 'sticker in non-sticker folder');
END;
"#;

/// v3 additions: provenance records that bind a Telegram chat/message source to
/// an individual GIF or sticker ref. A ref may be sourced from many distinct
/// messages; the (ref, source) pair is idempotent, and dropping a folder
/// membership never removes provenance already attached to the ref. Source rows
/// cascade with their owning entity, so they follow the existing retention
/// behavior (entities are never pruned on unfile, so provenance is retained too).
const SCHEMA_V3_ADD: &str = r#"
CREATE TABLE tg_sources (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id    INTEGER NOT NULL CHECK (chat_id BETWEEN -9007199254740991 AND 9007199254740991 AND chat_id <> 0),
    message_id INTEGER NOT NULL CHECK (message_id BETWEEN 1 AND 9007199254740991),
    UNIQUE (chat_id, message_id)
);

CREATE TABLE gif_sources (
    gif_id    INTEGER NOT NULL REFERENCES gifs(id) ON DELETE CASCADE,
    source_id INTEGER NOT NULL REFERENCES tg_sources(id) ON DELETE CASCADE,
    PRIMARY KEY (gif_id, source_id)
);

CREATE TABLE sticker_sources (
    ref_key   TEXT NOT NULL REFERENCES sticker_refs(ref_key) ON DELETE CASCADE,
    source_id INTEGER NOT NULL REFERENCES tg_sources(id) ON DELETE CASCADE,
    PRIMARY KEY (ref_key, source_id)
);
"#;

/// The local media catalog. One instance owns one SQLite file.
pub struct Catalog {
    conn: Connection,
}

impl Catalog {
    /// Opens (creating if necessary) a catalog at `path` and applies any pending
    /// schema migration.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// Opens an in-memory catalog. Useful for tests and short-lived scratch work.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        // Multiple connections may touch the same catalog file (e.g. the
        // concurrent open/append tests); wait for a contended write lock instead
        // of failing immediately.
        conn.busy_timeout(Duration::from_secs(5))?;
        // All transactions opened via `unchecked_transaction()` acquire an
        // immediate (write) lock up front, which is what both the migration and
        // the entity+membership writes require.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// Close the underlying connection, flushing any pending writes.
    pub fn close(self) -> Result<()> {
        self.conn.close().map_err(|(_conn, err)| Error::Sql(err))
    }

    // ---------------------------------------------------------------- folders

    /// Creates a folder of `kind`, optionally nested under `parent`.
    ///
    /// The parent's kind must match `kind`; otherwise
    /// [`Error::FolderKindMismatch`] is returned.
    pub fn create_folder(
        &self,
        kind: FolderKind,
        name: &str,
        parent: Option<FolderId>,
    ) -> Result<FolderId> {
        if name.is_empty() {
            return Err(Error::EmptyName);
        }
        if let Some(parent_id) = parent {
            let parent_kind = folder_kind(&self.conn, parent_id)?;
            if parent_kind != kind {
                return Err(Error::FolderKindMismatch {
                    expected: parent_kind,
                    got: kind,
                });
            }
        }
        self.conn.execute(
            "INSERT INTO folders (kind, name, parent_id) VALUES (?1, ?2, ?3)",
            params![kind.as_db(), name, parent.map(FolderId::as_i64)],
        )?;
        Ok(FolderId::from_raw(self.conn.last_insert_rowid()))
    }

    /// Renames a folder.
    pub fn rename_folder(&self, id: FolderId, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::EmptyName);
        }
        let changed = self.conn.execute(
            "UPDATE folders SET name = ?1 WHERE id = ?2",
            params![name, id.as_i64()],
        )?;
        if changed == 0 {
            return Err(Error::FolderNotFound(id));
        }
        Ok(())
    }

    /// Moves a folder and its subtree under `parent`, or to the root with `None`.
    /// Both folders must belong to the same tree. Memberships are unchanged.
    pub fn move_folder(&self, folder: FolderId, parent: Option<FolderId>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let kind = folder_kind(&tx, folder)?;
        if let Some(parent) = parent {
            let parent_kind = folder_kind(&tx, parent)?;
            if parent_kind != kind {
                return Err(Error::FolderKindMismatch {
                    expected: kind,
                    got: parent_kind,
                });
            }
            let would_cycle: bool = tx.query_row(
                "WITH RECURSIVE ancestors(id) AS (
                    SELECT ?2
                    UNION
                    SELECT f.parent_id FROM folders f JOIN ancestors a ON f.id = a.id
                    WHERE f.parent_id IS NOT NULL
                ) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id = ?1)",
                params![folder.as_i64(), parent.as_i64()],
                |row| row.get(0),
            )?;
            if would_cycle {
                return Err(Error::FolderCycle { folder, parent });
            }
        }
        tx.execute(
            "UPDATE folders SET parent_id = ?2 WHERE id = ?1",
            params![folder.as_i64(), parent.map(FolderId::as_i64)],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes a folder and (via foreign-key cascade) its descendant folders and
    /// their memberships. Idempotent if `id` is unknown.
    pub fn delete_folder(&self, id: FolderId) -> Result<()> {
        self.conn
            .execute("DELETE FROM folders WHERE id = ?1", params![id.as_i64()])?;
        Ok(())
    }

    /// Returns a folder snapshot, or [`Error::FolderNotFound`].
    pub fn folder(&self, id: FolderId) -> Result<Folder> {
        let raw = self
            .conn
            .query_row(
                "SELECT id, kind, name, parent_id FROM folders WHERE id = ?1",
                params![id.as_i64()],
                row_to_folder_raw,
            )
            .optional()?
            .ok_or(Error::FolderNotFound(id))?;
        self.folder_from_raw(raw)
    }

    /// Lists root folders of `kind` in ascending id order.
    pub fn list_root_folders(&self, kind: FolderKind) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, parent_id FROM folders WHERE parent_id IS NULL AND kind = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![kind.as_db()], row_to_folder_raw)?;
        self.collect_folders(rows)
    }

    /// Lists direct child folders of `parent` in ascending id order.
    pub fn children(&self, parent: FolderId) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, parent_id FROM folders WHERE parent_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![parent.as_i64()], row_to_folder_raw)?;
        self.collect_folders(rows)
    }

    // --------------------------------------------------------------------- gifs

    /// Files an animation into a GIF folder. The folder must be a GIF folder; the
    /// animation is created on first use and the membership is inserted only once.
    ///
    /// Idempotent: filing the same animation into the same folder again is a no-op.
    pub fn file_gif(&self, folder: FolderId, animation: &AnimationRef) -> Result<()> {
        // Entity creation and membership are one atomic, immediate transaction, so
        // a failure cannot leave behind a GIF with no folder membership.
        let tx = self.conn.unchecked_transaction()?;
        file_gif_inner(&tx, folder, animation)?;
        tx.commit()?;
        Ok(())
    }

    /// Removes an animation from a GIF folder. Idempotent.
    pub fn unfile_gif(&self, folder: FolderId, animation: &AnimationRef) -> Result<()> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Gif {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Gif,
                got: kind,
            });
        }
        let gif_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM gifs WHERE ref_key = ?1",
                params![animation.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(gif_id) = gif_id {
            self.conn.execute(
                "DELETE FROM folder_gifs WHERE folder_id = ?1 AND gif_id = ?2",
                params![folder.as_i64(), gif_id],
            )?;
        }
        Ok(())
    }

    /// Lists the animations filed into a GIF folder, in creation order.
    pub fn gifs_in_folder(&self, folder: FolderId) -> Result<Vec<AnimationRef>> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Gif {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Gif,
                got: kind,
            });
        }
        let mut stmt = self.conn.prepare(
            "SELECT g.ref_key FROM folder_gifs fg JOIN gifs g ON g.id = fg.gif_id WHERE fg.folder_id = ?1 ORDER BY g.id",
        )?;
        let rows = stmt.query_map(params![folder.as_i64()], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(AnimationRef::new(row?)?);
        }
        Ok(out)
    }

    /// Lists the GIF folders that contain the given animation, in ascending id order.
    pub fn folders_of_gif(&self, animation: &AnimationRef) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.kind, f.name, f.parent_id FROM folder_gifs fg JOIN gifs g ON g.id = fg.gif_id JOIN folders f ON f.id = fg.folder_id WHERE g.ref_key = ?1 ORDER BY f.id",
        )?;
        let rows = stmt.query_map(params![animation.as_str()], row_to_folder_raw)?;
        self.collect_folders(rows)
    }

    // -------------------------------------------------------------- collections

    /// Files an original Telegram pack (referenced by `pack_ref`) into a sticker
    /// folder, creating the source pack if it is not already known. Idempotent.
    pub fn file_source_pack(
        &self,
        folder: FolderId,
        pack_ref: &PackRef,
        name: &str,
    ) -> Result<CollectionId> {
        if name.is_empty() {
            return Err(Error::EmptyName);
        }
        // Creating the pack and adding the membership are one atomic, immediate
        // transaction so a failed membership cannot leave an orphan pack.
        let tx = self.conn.unchecked_transaction()?;
        let id = file_source_pack_inner(&tx, folder, pack_ref, name)?;
        tx.commit()?;
        Ok(CollectionId::from_raw(id))
    }

    /// Creates a locally curated pack (not yet filed into any folder).
    pub fn create_local_pack(&self, name: &str) -> Result<CollectionId> {
        create_local_pack_at(&self.conn, name)
    }

    /// Creates a locally curated pack and files it into a sticker folder.
    pub fn file_local_pack(&self, folder: FolderId, name: &str) -> Result<CollectionId> {
        // Pack creation and membership are one atomic, immediate transaction.
        let tx = self.conn.unchecked_transaction()?;
        let kind = folder_kind(&tx, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        let pack = create_local_pack_at(&tx, name)?;
        tx.execute(
            "INSERT INTO folder_collections (folder_id, collection_id) VALUES (?1, ?2) ON CONFLICT(folder_id, collection_id) DO NOTHING",
            params![folder.as_i64(), pack.as_i64()],
        )?;
        tx.commit()?;
        Ok(pack)
    }

    /// Files an existing pack into a sticker folder. Idempotent.
    pub fn add_pack_to_folder(&self, folder: FolderId, pack: CollectionId) -> Result<()> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        collection_kind(&self.conn, pack)?;
        self.conn.execute(
            "INSERT INTO folder_collections (folder_id, collection_id) VALUES (?1, ?2) ON CONFLICT(folder_id, collection_id) DO NOTHING",
            params![folder.as_i64(), pack.as_i64()],
        )?;
        Ok(())
    }

    /// Removes a pack from a sticker folder. Idempotent.
    pub fn remove_pack_from_folder(&self, folder: FolderId, pack: CollectionId) -> Result<()> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        self.conn.execute(
            "DELETE FROM folder_collections WHERE folder_id = ?1 AND collection_id = ?2",
            params![folder.as_i64(), pack.as_i64()],
        )?;
        Ok(())
    }

    /// Lists the packs filed into a sticker folder.
    pub fn packs_in_folder(&self, folder: FolderId) -> Result<Vec<Collection>> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.kind, c.ref_key, c.name FROM folder_collections fc JOIN collections c ON c.id = fc.collection_id WHERE fc.folder_id = ?1 ORDER BY c.id",
        )?;
        let rows = stmt.query_map(params![folder.as_i64()], row_to_collection_raw)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(self.collection_from_raw(row?)?);
        }
        Ok(out)
    }

    /// Lists the sticker folders that contain the given pack.
    pub fn folders_of_pack(&self, pack: CollectionId) -> Result<Vec<Folder>> {
        collection_kind(&self.conn, pack)?;
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.kind, f.name, f.parent_id FROM folder_collections fc JOIN folders f ON f.id = fc.folder_id WHERE fc.collection_id = ?1 ORDER BY f.id",
        )?;
        let rows = stmt.query_map(params![pack.as_i64()], row_to_folder_raw)?;
        self.collect_folders(rows)
    }

    /// Lists every collection (sticker pack) in the catalog regardless of folder
    /// membership, ordered by name then id. This is the catalog-wide view the UI
    /// uses for pickers; packs created but never filed into a folder are still
    /// included, and the ordering is stable across reopen.
    pub fn list_packs(&self) -> Result<Vec<Collection>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, kind, ref_key, name FROM collections ORDER BY name, id")?;
        let rows = stmt.query_map(params![], row_to_collection_raw)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(self.collection_from_raw(row?)?);
        }
        Ok(out)
    }

    /// Returns a collection snapshot, or [`Error::CollectionNotFound`].
    pub fn collection(&self, id: CollectionId) -> Result<Collection> {
        let raw = self
            .conn
            .query_row(
                "SELECT id, kind, ref_key, name FROM collections WHERE id = ?1",
                params![id.as_i64()],
                row_to_collection_raw,
            )
            .optional()?
            .ok_or(Error::CollectionNotFound(id))?;
        self.collection_from_raw(raw)
    }

    /// Deletes a pack, cascading to its folder memberships and stickers.
    /// Idempotent if `id` is unknown.
    pub fn delete_pack(&self, id: CollectionId) -> Result<()> {
        self.conn.execute(
            "DELETE FROM collections WHERE id = ?1",
            params![id.as_i64()],
        )?;
        Ok(())
    }

    /// Renames a pack. The new name must be non-empty; the pack must exist, or
    /// [`Error::CollectionNotFound`] is returned.
    pub fn rename_pack(&self, id: CollectionId, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::EmptyName);
        }
        let changed = self.conn.execute(
            "UPDATE collections SET name = ?1 WHERE id = ?2",
            params![name, id.as_i64()],
        )?;
        if changed == 0 {
            return Err(Error::CollectionNotFound(id));
        }
        Ok(())
    }

    // ----------------------------------------------------------------- stickers

    /// Appends a sticker to the end of a collection's ordered list. The same
    /// sticker ref may appear in many collections; this only affects the named
    /// collection. Idempotent if already present.
    pub fn add_sticker(&self, pack: CollectionId, sticker: &StickerRef) -> Result<()> {
        collection_kind(&self.conn, pack)?;
        // One statement computes the next position and inserts, so another writer
        // cannot observe an intermediate state; the targeted conflict clause means
        // only a duplicate (collection_id, ref_key) is suppressed, never a CHECK
        // or FK failure.
        self.conn.execute(
            "INSERT INTO stickers (collection_id, ref_key, position, hidden)
             SELECT ?1, ?2, COALESCE(MAX(position), -1) + 1, 0
               FROM stickers
              WHERE collection_id = ?1
             ON CONFLICT(collection_id, ref_key) DO NOTHING",
            params![pack.as_i64(), sticker.as_str()],
        )?;
        Ok(())
    }

    /// Inserts a sticker at a specific index in a collection's ordered list,
    /// shifting later stickers down. Idempotent if already present.
    pub fn insert_sticker_at(
        &self,
        pack: CollectionId,
        sticker: &StickerRef,
        index: usize,
    ) -> Result<()> {
        // The duplicate check and the mutation must share one immediate (write)
        // transaction so a concurrent insertion cannot slip in between them.
        let tx = self.conn.unchecked_transaction()?;
        collection_kind(&tx, pack)?;
        let exists: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM stickers WHERE collection_id = ?1 AND ref_key = ?2)",
            params![pack.as_i64(), sticker.as_str()],
            |row| row.get(0),
        )?;
        if exists != 0 {
            tx.commit()?;
            return Ok(());
        }
        renumber(&tx, pack)?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM stickers WHERE collection_id = ?1",
            params![pack.as_i64()],
            |row| row.get(0),
        )?;
        let slot = clamp_index_to_i64(index, count);
        tx.execute(
            "UPDATE stickers SET position = position + 1 WHERE collection_id = ?1 AND position >= ?2",
            params![pack.as_i64(), slot],
        )?;
        tx.execute(
            "INSERT INTO stickers (collection_id, ref_key, position, hidden) VALUES (?1, ?2, ?3, 0)",
            params![pack.as_i64(), sticker.as_str(), slot],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Removes a sticker from a collection. Idempotent.
    pub fn remove_sticker(&self, pack: CollectionId, sticker: &StickerRef) -> Result<()> {
        collection_kind(&self.conn, pack)?;
        self.conn.execute(
            "DELETE FROM stickers WHERE collection_id = ?1 AND ref_key = ?2",
            params![pack.as_i64(), sticker.as_str()],
        )?;
        Ok(())
    }

    /// Moves a sticker up/down by `delta` positions within a collection, persisting the
    /// fully renumbered order in a **single transaction**.
    ///
    /// This is the atomic replacement for the old `remove_sticker` + `insert_sticker_at`
    /// two-step reorder: a failure in the middle can no longer leave the collection with a
    /// valid order but the moved sticker silently missing, because either the whole move is
    /// committed or nothing is.
    ///
    /// Returns `Ok(true)` if the order changed, or `Ok(false)` when the sticker is absent,
    /// already at its target slot, or the extent cannot change (never an error for those
    /// cases). Any real error (kind mismatch, missing collection, SQL failure) rolls the
    /// transaction back, leaving the original order untouched.
    pub fn move_sticker(
        &self,
        pack: CollectionId,
        sticker: &StickerRef,
        delta: i32,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        collection_kind(&tx, pack)?;
        let mut keys: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT ref_key FROM stickers
                 WHERE collection_id = ?1
                 ORDER BY position, rowid",
            )?;
            let rows = stmt.query_map(params![pack.as_i64()], |row| row.get(0))?;
            let mut keys = Vec::new();
            for row in rows {
                keys.push(row?);
            }
            keys
        };
        let Some(current) = keys.iter().position(|k| k == sticker.as_str()) else {
            // Sticker is not in the collection: nothing to move.
            tx.commit()?;
            return Ok(false);
        };
        // Clamp the target so pushing a delta past either end is a bounded no-op rather
        // than an out-of-range index.
        let target = (current as i64 + i64::from(delta)).clamp(0, keys.len() as i64 - 1) as usize;
        if target == current {
            tx.commit()?;
            return Ok(false);
        }
        let key = keys.remove(current);
        keys.insert(target, key);
        // Rewrite every position inside the same transaction; if any write fails the
        // whole move rolls back and the prior order is preserved.
        for (i, k) in keys.iter().enumerate() {
            tx.execute(
                "UPDATE stickers SET position = ?1
                 WHERE collection_id = ?2 AND ref_key = ?3",
                params![i as i64, pack.as_i64(), k],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Sets the local hide flag on a sticker in a source pack.
    ///
    /// This is a local preference: it never mutates the remote pack and never
    /// affects other collections (such as curated packs) that also reference the
    /// same sticker ref.
    pub fn set_sticker_hidden(
        &self,
        pack: CollectionId,
        sticker: &StickerRef,
        hidden: bool,
    ) -> Result<()> {
        let kind = collection_kind(&self.conn, pack)?;
        if kind != CollectionKind::Source {
            return Err(Error::CollectionKindMismatch {
                expected: CollectionKind::Source,
                got: kind,
            });
        }
        let changed = self.conn.execute(
            "UPDATE stickers SET hidden = ?1 WHERE collection_id = ?2 AND ref_key = ?3",
            params![i32::from(hidden), pack.as_i64(), sticker.as_str()],
        )?;
        if changed == 0 {
            return Err(Error::StickerNotFound {
                collection: pack,
                sticker: sticker.as_str().to_owned(),
            });
        }
        Ok(())
    }

    /// Reads the local hide flag for a source-pack sticker.
    pub fn sticker_hidden(&self, pack: CollectionId, sticker: &StickerRef) -> Result<bool> {
        let kind = collection_kind(&self.conn, pack)?;
        if kind != CollectionKind::Source {
            return Err(Error::CollectionKindMismatch {
                expected: CollectionKind::Source,
                got: kind,
            });
        }
        let value: i64 = self
            .conn
            .query_row(
                "SELECT hidden FROM stickers WHERE collection_id = ?1 AND ref_key = ?2",
                params![pack.as_i64(), sticker.as_str()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::StickerNotFound {
                collection: pack,
                sticker: sticker.as_str().to_owned(),
            })?;
        Ok(value != 0)
    }

    /// Lists a collection's stickers in their ordered positions.
    ///
    /// The returned [`StickerEntry::position`] is always a dense zero-based list
    /// index (0..n-1) in the current order, even though the internal `position`
    /// column may be sparse after a sticker is removed.
    pub fn list_stickers(&self, pack: CollectionId) -> Result<Vec<StickerEntry>> {
        collection_kind(&self.conn, pack)?;
        let mut stmt = self.conn.prepare(
            "SELECT ref_key, hidden FROM stickers WHERE collection_id = ?1 ORDER BY position, rowid",
        )?;
        let rows = stmt.query_map(params![pack.as_i64()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for (index, row) in rows.enumerate() {
            let (key, hidden) = row?;
            out.push(StickerEntry {
                sticker: StickerRef::new(key)?,
                position: index,
                hidden: hidden != 0,
            });
        }
        Ok(out)
    }

    // ------------------------------------ root and direct sticker membership

    /// Saves an animation to the GIF library root. Idempotent. The root is a
    /// membership view; there is no reserved folder row backing it.
    pub fn save_gif(&self, animation: &AnimationRef) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO gifs (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
            params![animation.as_str()],
        )?;
        let gif_id: i64 = tx.query_row(
            "SELECT id FROM gifs WHERE ref_key = ?1",
            params![animation.as_str()],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO gif_root_members (gif_id) VALUES (?1) ON CONFLICT(gif_id) DO NOTHING",
            params![gif_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Removes an animation from the GIF library root only. The animation and any
    /// folder memberships are untouched. Idempotent.
    pub fn remove_gif_from_root(&self, animation: &AnimationRef) -> Result<()> {
        let gif_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM gifs WHERE ref_key = ?1",
                params![animation.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(gif_id) = gif_id {
            self.conn.execute(
                "DELETE FROM gif_root_members WHERE gif_id = ?1",
                params![gif_id],
            )?;
        }
        Ok(())
    }

    /// Lists the animations saved to the GIF library root.
    pub fn gifs_in_root(&self) -> Result<Vec<AnimationRef>> {
        let mut stmt = self.conn.prepare(
            "SELECT g.ref_key FROM gif_root_members m JOIN gifs g ON g.id = m.gif_id ORDER BY g.id",
        )?;
        let rows = stmt.query_map(params![], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(AnimationRef::new(row?)?);
        }
        Ok(out)
    }

    /// Saves a sticker ref to the sticker library root. Idempotent. This never
    /// touches collection hide flags or pack membership.
    pub fn save_sticker(&self, sticker: &StickerRef) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO sticker_refs (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
            params![sticker.as_str()],
        )?;
        tx.execute(
            "INSERT INTO sticker_root_members (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
            params![sticker.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Removes a sticker ref from the sticker library root only. Other copies
    /// (packs, folders) are untouched. Idempotent.
    pub fn remove_sticker_from_root(&self, sticker: &StickerRef) -> Result<()> {
        self.conn.execute(
            "DELETE FROM sticker_root_members WHERE ref_key = ?1",
            params![sticker.as_str()],
        )?;
        Ok(())
    }

    /// Lists the sticker refs saved to the sticker library root.
    pub fn stickers_in_root(&self) -> Result<Vec<StickerRef>> {
        let mut stmt = self
            .conn
            .prepare("SELECT ref_key FROM sticker_root_members ORDER BY ref_key")?;
        let rows = stmt.query_map(params![], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(StickerRef::new(row?)?);
        }
        Ok(out)
    }

    /// Files a sticker ref directly into a sticker folder, creating no pack and
    /// never touching hide flags. Idempotent.
    pub fn file_sticker_to_folder(&self, folder: FolderId, sticker: &StickerRef) -> Result<()> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO sticker_refs (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
            params![sticker.as_str()],
        )?;
        tx.execute(
            "INSERT INTO folder_stickers (folder_id, ref_key) VALUES (?1, ?2) ON CONFLICT(folder_id, ref_key) DO NOTHING",
            params![folder.as_i64(), sticker.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Removes a sticker ref from just this sticker folder. Other copies (root,
    /// packs, other folders) are untouched. Idempotent.
    pub fn unfile_sticker_from_folder(&self, folder: FolderId, sticker: &StickerRef) -> Result<()> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        self.conn.execute(
            "DELETE FROM folder_stickers WHERE folder_id = ?1 AND ref_key = ?2",
            params![folder.as_i64(), sticker.as_str()],
        )?;
        Ok(())
    }

    /// Lists the sticker refs held directly by a sticker folder (distinct from
    /// the pack rows tracked by `folder_collections`).
    pub fn stickers_in_folder(&self, folder: FolderId) -> Result<Vec<StickerRef>> {
        let kind = folder_kind(&self.conn, folder)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
        let mut stmt = self
            .conn
            .prepare("SELECT ref_key FROM folder_stickers WHERE folder_id = ?1 ORDER BY ref_key")?;
        let rows = stmt.query_map(params![folder.as_i64()], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(StickerRef::new(row?)?);
        }
        Ok(out)
    }

    // ----------------------------------------------------- telegram provenance

    /// Saves a GIF together with the Telegram chat/message it was copied from,
    /// filing it either into the GIF library root (`folder == None`) or into a
    /// named GIF folder.
    ///
    /// The entity, membership and provenance are inserted atomically, so a
    /// wrong-kind or missing folder writes nothing. Filing is idempotent per
    /// (ref, source) pair; the same animation may accumulate many distinct
    /// sources, and dropping a folder membership never removes provenance that
    /// another filing still holds. This method stores only the numeric source
    /// pair; it never persists bytes, paths, handles or credentials.
    pub fn save_telegram_gif(
        &self,
        folder: Option<FolderId>,
        animation: &AnimationRef,
        source: TelegramMessageSource,
    ) -> Result<()> {
        source.validate()?;
        let tx = self.conn.unchecked_transaction()?;
        save_telegram_gif_inner(&tx, folder, animation, &source)?;
        tx.commit()?;
        Ok(())
    }

    /// Saves a sticker together with the Telegram chat/message it was copied
    /// from, filing it either into the sticker library root (`folder == None`),
    /// or into a named sticker folder.
    ///
    /// Same atomicity and idempotency guarantees and the same no-bytes/no-secrets
    /// rule as [`Catalog::save_telegram_gif`].
    pub fn save_telegram_sticker(
        &self,
        folder: Option<FolderId>,
        sticker: &StickerRef,
        source: TelegramMessageSource,
    ) -> Result<()> {
        source.validate()?;
        let tx = self.conn.unchecked_transaction()?;
        save_telegram_sticker_inner(&tx, folder, sticker, &source)?;
        tx.commit()?;
        Ok(())
    }

    /// Lists up to 32 candidate Telegram sources for a GIF, deterministically
    /// ordered by chat id then message id. Bounded so a UI listing never loads
    /// an unbounded set; ideal for a "copy again from" picker.
    pub fn telegram_sources_for_gif(
        &self,
        animation: &AnimationRef,
    ) -> Result<Vec<TelegramMessageSource>> {
        fetch_telegram_sources(&self.conn, GIF_SOURCES_SQL, animation.as_str())
    }

    /// Lists up to 32 candidate Telegram sources for a sticker, deterministically
    /// ordered by chat id then message id.
    pub fn telegram_sources_for_sticker(
        &self,
        sticker: &StickerRef,
    ) -> Result<Vec<TelegramMessageSource>> {
        fetch_telegram_sources(&self.conn, STICKER_SOURCES_SQL, sticker.as_str())
    }

    // ------------------------------------------------------------------ helpers

    fn collect_folders<F>(&self, rows: rusqlite::MappedRows<'_, F>) -> Result<Vec<Folder>>
    where
        F: FnMut(&Row<'_>) -> rusqlite::Result<(i64, String, String, Option<i64>)>,
    {
        let mut out = Vec::new();
        for row in rows {
            out.push(self.folder_from_raw(row?)?);
        }
        Ok(out)
    }

    fn folder_from_raw(&self, raw: (i64, String, String, Option<i64>)) -> Result<Folder> {
        let (id, kind_raw, name, parent_raw) = raw;
        let kind = FolderKind::from_db(&kind_raw).ok_or_else(|| Error::InvalidDbValue(kind_raw))?;
        Ok(Folder {
            id: FolderId::from_raw(id),
            kind,
            name,
            parent: parent_raw.map(FolderId::from_raw),
        })
    }

    fn collection_from_raw(
        &self,
        raw: (i64, String, Option<String>, String),
    ) -> Result<Collection> {
        let (id, kind_raw, ref_key, name) = raw;
        let kind =
            CollectionKind::from_db(&kind_raw).ok_or_else(|| Error::InvalidDbValue(kind_raw))?;
        Ok(Collection {
            id: CollectionId::from_raw(id),
            kind,
            name,
            ref_key,
        })
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    // Fast path: the schema is already current, so no write lock is needed and
    // a concurrent opener is unaffected.
    let current: i64 = conn.query_row("PRAGMA user_version", params![], |row| row.get(0))?;
    if current == SCHEMA_VERSION {
        return Ok(());
    }
    // Slow path (fresh DB): take an immediate write lock and re-check the version
    // inside it so a concurrent opener cannot run the migration twice.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", params![], |row| row.get(0))?;
    match version {
        // Fresh database: build the current (v3) schema from scratch.
        0 => {
            tx.execute_batch(SCHEMA_V1)?;
            tx.execute_batch(SCHEMA_V2_ADD)?;
            tx.execute_batch(SCHEMA_V3_ADD)?;
        }
        // An existing v1 catalog: apply the v2 and v3 deltas, preserving all data.
        1 => {
            tx.execute_batch(SCHEMA_V2_ADD)?;
            tx.execute_batch(SCHEMA_V3_ADD)?;
        }
        // An existing v2 catalog: apply only the v3 delta, preserving all data.
        2 => {
            tx.execute_batch(SCHEMA_V3_ADD)?;
        }
        v if v == SCHEMA_VERSION => {}
        other => return Err(Error::UnsupportedVersion(other)),
    }
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    tx.commit()?;
    Ok(())
}

fn row_to_folder_raw(row: &Row<'_>) -> rusqlite::Result<(i64, String, String, Option<i64>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn row_to_collection_raw(row: &Row<'_>) -> rusqlite::Result<(i64, String, Option<String>, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

// ------------------------------------------------------------------ live helpers
//
// These take a `&Connection`, so each one can run against either the catalog's
// own connection or a `Transaction` (which derefs to `Connection`). This is what
// lets a caller-side method wrap entity creation and membership in a single
// immediate transaction while still validating folder kind inside the lock.

fn folder_kind(conn: &Connection, id: FolderId) -> Result<FolderKind> {
    let raw: String = conn
        .query_row(
            "SELECT kind FROM folders WHERE id = ?1",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::FolderNotFound(id))?;
    FolderKind::from_db(&raw).ok_or_else(|| Error::InvalidDbValue(raw))
}

fn collection_kind(conn: &Connection, id: CollectionId) -> Result<CollectionKind> {
    let raw: String = conn
        .query_row(
            "SELECT kind FROM collections WHERE id = ?1",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::CollectionNotFound(id))?;
    CollectionKind::from_db(&raw).ok_or_else(|| Error::InvalidDbValue(raw))
}

fn upsert_source_pack(conn: &Connection, pack_ref: &PackRef, name: &str) -> Result<i64> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM collections WHERE kind = 'source' AND ref_key = ?1",
            params![pack_ref.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    let id = match existing {
        Some(id) => {
            conn.execute(
                "UPDATE collections SET name = ?1 WHERE id = ?2",
                params![name, id],
            )?;
            id
        }
        None => {
            conn.execute(
                "INSERT INTO collections (kind, ref_key, name) VALUES ('source', ?1, ?2)",
                params![pack_ref.as_str(), name],
            )?;
            conn.last_insert_rowid()
        }
    };
    Ok(id)
}

fn create_local_pack_at(conn: &Connection, name: &str) -> Result<CollectionId> {
    if name.is_empty() {
        return Err(Error::EmptyName);
    }
    conn.execute(
        "INSERT INTO collections (kind, ref_key, name) VALUES ('local', NULL, ?1)",
        params![name],
    )?;
    Ok(CollectionId::from_raw(conn.last_insert_rowid()))
}

fn file_gif_inner(conn: &Connection, folder: FolderId, animation: &AnimationRef) -> Result<()> {
    let kind = folder_kind(conn, folder)?;
    if kind != FolderKind::Gif {
        return Err(Error::FolderKindMismatch {
            expected: FolderKind::Gif,
            got: kind,
        });
    }
    conn.execute(
        "INSERT INTO gifs (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
        params![animation.as_str()],
    )?;
    let gif_id: i64 = conn.query_row(
        "SELECT id FROM gifs WHERE ref_key = ?1",
        params![animation.as_str()],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO folder_gifs (folder_id, gif_id) VALUES (?1, ?2) ON CONFLICT(folder_id, gif_id) DO NOTHING",
        params![folder.as_i64(), gif_id],
    )?;
    Ok(())
}

fn file_source_pack_inner(
    conn: &Connection,
    folder: FolderId,
    pack_ref: &PackRef,
    name: &str,
) -> Result<i64> {
    let kind = folder_kind(conn, folder)?;
    if kind != FolderKind::Sticker {
        return Err(Error::FolderKindMismatch {
            expected: FolderKind::Sticker,
            got: kind,
        });
    }
    let id = upsert_source_pack(conn, pack_ref, name)?;
    conn.execute(
        "INSERT INTO folder_collections (folder_id, collection_id) VALUES (?1, ?2) ON CONFLICT(folder_id, collection_id) DO NOTHING",
        params![folder.as_i64(), id],
    )?;
    Ok(id)
}

fn renumber(conn: &Connection, collection: CollectionId) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT ref_key FROM stickers WHERE collection_id = ?1 ORDER BY position, rowid",
    )?;
    let keys: Vec<String> = stmt
        .query_map(params![collection.as_i64()], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (i, key) in keys.into_iter().enumerate() {
        conn.execute(
            "UPDATE stickers SET position = ?1 WHERE collection_id = ?2 AND ref_key = ?3",
            params![i as i64, collection.as_i64(), key],
        )?;
    }
    Ok(())
}

fn clamp_index_to_i64(index: usize, count: i64) -> i64 {
    // `usize` may exceed `i64::MAX` on 64-bit targets (e.g. `usize::MAX`), so
    // clamp before casting so large indices behave as "append at the end".
    let index = if index > i64::MAX as usize {
        i64::MAX
    } else {
        index as i64
    };
    index.min(count)
}

// ------------------------------------------------------- telegram provenance
//
// These helpers also run against a `&Connection` (a transaction derefs to
// `Connection`), so the public save methods can validate folder kind, create the
// entity, add the provenance and add the membership inside one immediate
// transaction. A wrong-kind or missing folder errors out before any row is
// written; the transaction is dropped and rolled back.

/// Deterministic, bounded query for a GIF's candidate Telegram sources.
const GIF_SOURCES_SQL: &str = "SELECT s.chat_id, s.message_id
    FROM gif_sources gs
    JOIN tg_sources s ON s.id = gs.source_id
    WHERE gs.gif_id = (SELECT id FROM gifs WHERE ref_key = ?1)
    ORDER BY s.chat_id, s.message_id
    LIMIT 32";

/// Deterministic, bounded query for a sticker's candidate Telegram sources.
const STICKER_SOURCES_SQL: &str = "SELECT s.chat_id, s.message_id
    FROM sticker_sources ss
    JOIN tg_sources s ON s.id = ss.source_id
    WHERE ss.ref_key = ?1
    ORDER BY s.chat_id, s.message_id
    LIMIT 32";

fn row_to_tg_source(row: &Row<'_>) -> rusqlite::Result<TelegramMessageSource> {
    Ok(TelegramMessageSource {
        chat_id: row.get(0)?,
        message_id: row.get(1)?,
    })
}

fn fetch_telegram_sources(
    conn: &Connection,
    query: &str,
    ref_key: &str,
) -> Result<Vec<TelegramMessageSource>> {
    let mut stmt = conn.prepare(query)?;
    let rows = stmt.query_map(params![ref_key], row_to_tg_source)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Normalizes a Telegram source, returning its `tg_sources.id`. Idempotent: a
/// repeated (chat_id, message_id) pair reuses the existing row.
fn upsert_tg_source(conn: &Connection, source: &TelegramMessageSource) -> Result<i64> {
    conn.execute(
        "INSERT INTO tg_sources (chat_id, message_id) VALUES (?1, ?2) ON CONFLICT(chat_id, message_id) DO NOTHING",
        params![source.chat_id, source.message_id],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM tg_sources WHERE chat_id = ?1 AND message_id = ?2",
        params![source.chat_id, source.message_id],
        |row| row.get(0),
    )?;
    Ok(id)
}

fn save_telegram_gif_inner(
    conn: &Connection,
    folder: Option<FolderId>,
    animation: &AnimationRef,
    source: &TelegramMessageSource,
) -> Result<()> {
    if let Some(folder_id) = folder {
        let kind = folder_kind(conn, folder_id)?;
        if kind != FolderKind::Gif {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Gif,
                got: kind,
            });
        }
    }
    conn.execute(
        "INSERT INTO gifs (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
        params![animation.as_str()],
    )?;
    let gif_id: i64 = conn.query_row(
        "SELECT id FROM gifs WHERE ref_key = ?1",
        params![animation.as_str()],
        |row| row.get(0),
    )?;
    let source_id = upsert_tg_source(conn, source)?;
    conn.execute(
        "INSERT INTO gif_sources (gif_id, source_id) VALUES (?1, ?2) ON CONFLICT(gif_id, source_id) DO NOTHING",
        params![gif_id, source_id],
    )?;
    match folder {
        Some(folder_id) => {
            conn.execute(
                "INSERT INTO folder_gifs (folder_id, gif_id) VALUES (?1, ?2) ON CONFLICT(folder_id, gif_id) DO NOTHING",
                params![folder_id.as_i64(), gif_id],
            )?;
        }
        None => {
            conn.execute(
                "INSERT INTO gif_root_members (gif_id) VALUES (?1) ON CONFLICT(gif_id) DO NOTHING",
                params![gif_id],
            )?;
        }
    }
    Ok(())
}

fn save_telegram_sticker_inner(
    conn: &Connection,
    folder: Option<FolderId>,
    sticker: &StickerRef,
    source: &TelegramMessageSource,
) -> Result<()> {
    if let Some(folder_id) = folder {
        let kind = folder_kind(conn, folder_id)?;
        if kind != FolderKind::Sticker {
            return Err(Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: kind,
            });
        }
    }
    conn.execute(
        "INSERT INTO sticker_refs (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
        params![sticker.as_str()],
    )?;
    let source_id = upsert_tg_source(conn, source)?;
    conn.execute(
        "INSERT INTO sticker_sources (ref_key, source_id) VALUES (?1, ?2) ON CONFLICT(ref_key, source_id) DO NOTHING",
        params![sticker.as_str(), source_id],
    )?;
    match folder {
        Some(folder_id) => {
            conn.execute(
                "INSERT INTO folder_stickers (folder_id, ref_key) VALUES (?1, ?2) ON CONFLICT(folder_id, ref_key) DO NOTHING",
                params![folder_id.as_i64(), sticker.as_str()],
            )?;
        }
        None => {
            conn.execute(
                "INSERT INTO sticker_root_members (ref_key) VALUES (?1) ON CONFLICT(ref_key) DO NOTHING",
                params![sticker.as_str()],
            )?;
        }
    }
    Ok(())
}
