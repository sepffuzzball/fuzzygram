//! Integration tests for the local media catalog.

use std::collections::HashSet;
use std::path::PathBuf;
use std::thread;

use fuzzygram::{
    AnimationRef, Catalog, CollectionId, CollectionKind, Error, FolderId, FolderKind, PackRef,
    StickerRef, TelegramMessageSource,
};

// ---------------------------------------------------------------- test helpers

fn anim(value: &str) -> AnimationRef {
    AnimationRef::new(value).unwrap()
}

fn pack(value: &str) -> PackRef {
    PackRef::new(value).unwrap()
}

fn sticker(value: &str) -> StickerRef {
    StickerRef::new(value).unwrap()
}

/// A unique on-disk database path for the given test name.
fn temp_db(name: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "fuzzygram_test_{}_{}.sqlite",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn find_by_name(folders: &[fuzzygram::Folder], name: &str) -> FolderId {
    folders
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("folder {name:?} not found"))
        .id
}

/// A valid Telegram provenance source for tests.
fn tg(chat_id: i64, message_id: i64) -> TelegramMessageSource {
    TelegramMessageSource::new(chat_id, message_id).unwrap()
}

#[test]
fn moving_folders_preserves_subtree_and_rejects_cycles() {
    let cat = Catalog::open_in_memory().unwrap();
    let memes = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    let office = cat.create_folder(FolderKind::Gif, "Office", None).unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let pokemon = cat
        .create_folder(FolderKind::Gif, "Pokémon", Some(memes))
        .unwrap();
    let pikachu = cat
        .create_folder(FolderKind::Gif, "Pikachu", Some(pokemon))
        .unwrap();
    let gif = anim("move-test");
    cat.file_gif(pikachu, &gif).unwrap();

    for parent in [pokemon, pikachu] {
        assert!(matches!(
            cat.move_folder(pokemon, Some(parent)),
            Err(Error::FolderCycle { .. })
        ));
    }
    assert!(matches!(
        cat.move_folder(pokemon, Some(sfw)),
        Err(Error::FolderKindMismatch { .. })
    ));
    assert_eq!(cat.folder(pokemon).unwrap().parent, Some(memes));

    cat.move_folder(pokemon, Some(office)).unwrap();
    assert!(cat.children(memes).unwrap().is_empty());
    assert_eq!(cat.children(office).unwrap()[0].id, pokemon);
    assert_eq!(cat.children(pokemon).unwrap()[0].id, pikachu);
    assert_eq!(cat.gifs_in_folder(pikachu).unwrap(), vec![gif]);

    cat.move_folder(pokemon, None).unwrap();
    assert_eq!(cat.folder(pokemon).unwrap().parent, None);
}

// ------------------------------------------------------------------ gif trees

#[test]
fn nested_gif_branches_and_kind_validation() {
    let cat = Catalog::open_in_memory().unwrap();

    // Two separate GIF branches under one tree root each.
    let memes = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    let pokemon = cat
        .create_folder(FolderKind::Gif, "Pokemon", Some(memes))
        .unwrap();
    let pikachu = cat
        .create_folder(FolderKind::Gif, "Pikachu", Some(pokemon))
        .unwrap();
    let office = cat.create_folder(FolderKind::Gif, "Office", None).unwrap();
    let tableflip = cat
        .create_folder(FolderKind::Gif, "Tableflip", Some(office))
        .unwrap();

    let roots = cat.list_root_folders(FolderKind::Gif).unwrap();
    assert_eq!(roots.len(), 2);
    let memes_folder = cat.folder(memes).unwrap();
    assert_eq!(memes_folder.parent, None);
    assert_eq!(memes_folder.kind, FolderKind::Gif);

    assert_eq!(
        cat.children(memes)
            .unwrap()
            .iter()
            .map(|f| f.id)
            .collect::<Vec<_>>(),
        vec![pokemon]
    );
    assert_eq!(
        cat.children(pokemon)
            .unwrap()
            .iter()
            .map(|f| f.id)
            .collect::<Vec<_>>(),
        vec![pikachu]
    );
    assert_eq!(
        cat.children(office)
            .unwrap()
            .iter()
            .map(|f| f.id)
            .collect::<Vec<_>>(),
        vec![tableflip]
    );

    // A GIF folder cannot be nested under a sticker folder.
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let err = cat
        .create_folder(FolderKind::Gif, "MemesJr", Some(sfw))
        .unwrap_err();
    assert!(matches!(
        err,
        Error::FolderKindMismatch {
            expected: FolderKind::Sticker,
            got: FolderKind::Gif
        }
    ));

    // A sticker folder cannot be nested under a GIF folder.
    let err = cat
        .create_folder(FolderKind::Sticker, "Stickers", Some(pikachu))
        .unwrap_err();
    assert!(matches!(
        err,
        Error::FolderKindMismatch {
            expected: FolderKind::Gif,
            got: FolderKind::Sticker
        }
    ));

    // Empty names are rejected.
    assert!(matches!(
        cat.create_folder(FolderKind::Gif, "", None).unwrap_err(),
        Error::EmptyName
    ));
}

// ------------------------------------------------------------- gif membership

#[test]
fn gif_multi_folder_membership_and_idempotency() {
    let cat = Catalog::open_in_memory().unwrap();
    let a = cat.create_folder(FolderKind::Gif, "A", None).unwrap();
    let b = cat.create_folder(FolderKind::Gif, "B", Some(a)).unwrap();

    let cat_anim = anim("telegram://animation/42");
    cat.file_gif(b, &cat_anim).unwrap();
    cat.file_gif(a, &cat_anim).unwrap();

    // The same animation is visible from both folders in the tree.
    assert_eq!(cat.gifs_in_folder(a).unwrap(), vec![cat_anim.clone()]);
    assert_eq!(cat.gifs_in_folder(b).unwrap(), vec![cat_anim.clone()]);
    let mut containing = cat.folders_of_gif(&cat_anim).unwrap();
    containing.sort_by_key(|f| f.id.as_i64());
    assert_eq!(containing.len(), 2);

    // Duplicate filing is idempotent: no second membership is created.
    cat.file_gif(b, &cat_anim).unwrap();
    assert_eq!(cat.gifs_in_folder(b).unwrap().len(), 1);

    // Removing from one folder leaves the other intact.
    cat.unfile_gif(b, &cat_anim).unwrap();
    assert_eq!(cat.gifs_in_folder(b).unwrap().len(), 0);
    assert_eq!(cat.gifs_in_folder(a).unwrap(), vec![cat_anim.clone()]);

    // Wrong folder kind/unknown folder are rejected.
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let err = cat.file_gif(sfw, &cat_anim).unwrap_err();
    assert!(matches!(
        err,
        Error::FolderKindMismatch {
            expected: FolderKind::Gif,
            got: FolderKind::Sticker
        }
    ));
    let ghost = FolderId::from_raw(999_999);
    assert!(matches!(
        cat.file_gif(ghost, &cat_anim).unwrap_err(),
        Error::FolderNotFound(_)
    ));
}

// ---------------------------------------------------------- packs and folders

#[test]
fn sticker_packs_cross_folders_without_aliasing() {
    let cat = Catalog::open_in_memory().unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let memes = cat
        .create_folder(FolderKind::Sticker, "Memes", None)
        .unwrap();

    let source_ref = pack("telegram://pack/7");
    let p1 = cat
        .file_source_pack(sfw, &source_ref, "Pokemon Pack")
        .unwrap();
    let p2 = cat
        .file_source_pack(memes, &source_ref, "Pokemon Pack")
        .unwrap();
    assert_eq!(p1, p2);

    // The same source pack is now filed into two folders.
    assert!(cat.packs_in_folder(sfw).unwrap().iter().any(|c| c.id == p1));
    assert!(
        cat.packs_in_folder(memes)
            .unwrap()
            .iter()
            .any(|c| c.id == p1)
    );
    assert_eq!(cat.folders_of_pack(p1).unwrap().len(), 2);

    // Duplicate filing is idempotent.
    cat.add_pack_to_folder(sfw, p1).unwrap();
    assert_eq!(cat.packs_in_folder(sfw).unwrap().len(), 1);

    // A local curated pack can be filed into multiple folders too.
    let local = cat.create_local_pack("Eevee").unwrap();
    cat.add_pack_to_folder(sfw, local).unwrap();
    cat.add_pack_to_folder(memes, local).unwrap();
    assert_eq!(cat.folders_of_pack(local).unwrap().len(), 2);
    assert_ne!(local, p1);

    // Wrong folder kind/unknown pack are rejected.
    let gif_root = cat.create_folder(FolderKind::Gif, "G", None).unwrap();
    let err = cat
        .file_source_pack(gif_root, &pack("telegram://pack/8"), "X")
        .unwrap_err();
    assert!(matches!(
        err,
        Error::FolderKindMismatch {
            expected: FolderKind::Sticker,
            got: FolderKind::Gif
        }
    ));
    let ghost = CollectionId::from_raw(999_999);
    assert!(matches!(
        cat.add_pack_to_folder(sfw, ghost).unwrap_err(),
        Error::CollectionNotFound(_)
    ));
}

// ------------------------------------------------ curation order and hiding

#[test]
fn curation_order_and_hidden_flag_are_independent() {
    let cat = Catalog::open_in_memory().unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let source_ref = pack("telegram://pack/9");
    let source = cat
        .file_source_pack(sfw, &source_ref, "Source Pack")
        .unwrap();

    let s1 = sticker("telegram://sticker/1");
    let s2 = sticker("telegram://sticker/2");
    let s3 = sticker("telegram://sticker/3");

    // Source pack holds the stickers in Telegram's natural order.
    cat.add_sticker(source, &s3).unwrap();
    cat.add_sticker(source, &s1).unwrap();
    cat.add_sticker(source, &s2).unwrap();

    // A curated pack pulls the same refs into a different, explicit order.
    let curated = cat.create_local_pack("Curated").unwrap();
    cat.insert_sticker_at(curated, &s1, 0).unwrap();
    cat.insert_sticker_at(curated, &s3, 1).unwrap();
    cat.insert_sticker_at(curated, &s2, 0).unwrap();

    let curated_entries = cat.list_stickers(curated).unwrap();
    let curated_order: Vec<&str> = curated_entries.iter().map(|e| e.sticker.as_str()).collect();
    assert_eq!(
        curated_order,
        vec![
            "telegram://sticker/2",
            "telegram://sticker/1",
            "telegram://sticker/3"
        ]
    );

    // Hiding a sticker in the source pack is a local preference only.
    cat.set_sticker_hidden(source, &s2, true).unwrap();
    assert!(cat.sticker_hidden(source, &s2).unwrap());
    assert!(!cat.sticker_hidden(source, &s1).unwrap());

    // It does not change the curated pack's contents or order.
    let curated_after = cat.list_stickers(curated).unwrap();
    assert_eq!(
        curated_after
            .iter()
            .map(|e| e.sticker.as_str())
            .collect::<Vec<_>>(),
        vec![
            "telegram://sticker/2",
            "telegram://sticker/1",
            "telegram://sticker/3"
        ]
    );
    assert!(curated_after.iter().all(|e| !e.hidden));

    // It does not touch the remote pack data; the source entry is just flagged.
    let source_list = cat.list_stickers(source).unwrap();
    assert!(
        source_list
            .iter()
            .find(|e| e.sticker.as_str() == "telegram://sticker/2")
            .unwrap()
            .hidden
    );

    // Hiding is scoped to source packs; a curated pack rejects it.
    let err = cat.set_sticker_hidden(curated, &s2, true).unwrap_err();
    assert!(matches!(
        err,
        Error::CollectionKindMismatch {
            expected: CollectionKind::Source,
            got: CollectionKind::Local
        }
    ));

    // Duplicate stickers in a pack collapse to one entry.
    cat.add_sticker(curated, &s1).unwrap();
    assert_eq!(cat.list_stickers(curated).unwrap().len(), 3);
}

// ------------------------------------------------------------- persistence

#[test]
fn persists_across_reopen() {
    let path = temp_db("reopen");
    {
        let cat = Catalog::open(&path).unwrap();
        let g = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
        cat.create_folder(FolderKind::Gif, "Pokemon", Some(g))
            .unwrap();
        let a = anim("telegram://animation/1");
        cat.file_gif(g, &a).unwrap();

        let s = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
        let p = cat
            .file_source_pack(s, &pack("telegram://pack/1"), "P")
            .unwrap();
        cat.add_sticker(p, &sticker("telegram://sticker/1"))
            .unwrap();
        cat.set_sticker_hidden(p, &sticker("telegram://sticker/1"), true)
            .unwrap();
        cat.close().unwrap();
    }

    {
        let cat = Catalog::open(&path).unwrap();
        let roots = cat.list_root_folders(FolderKind::Gif).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].name, "Memes");
        let g = roots[0].id;
        assert_eq!(
            cat.children(g)
                .unwrap()
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Pokemon"]
        );
        assert_eq!(
            cat.gifs_in_folder(g).unwrap(),
            vec![anim("telegram://animation/1")]
        );

        let sfw = find_by_name(&cat.list_root_folders(FolderKind::Sticker).unwrap(), "SFW");
        let packs = cat.packs_in_folder(sfw).unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].name, "P");
        assert!(
            cat.sticker_hidden(packs[0].id, &sticker("telegram://sticker/1"))
                .unwrap()
        );
    }

    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------- invalid refs and no aliasing

#[test]
fn invalid_refs_and_no_local_remote_aliasing() {
    // Empty refs are rejected at the type boundary.
    assert!(matches!(
        AnimationRef::new("").unwrap_err(),
        Error::InvalidRef
    ));
    assert!(matches!(PackRef::new("").unwrap_err(), Error::InvalidRef));
    assert!(matches!(
        StickerRef::new("").unwrap_err(),
        Error::InvalidRef
    ));

    let cat = Catalog::open_in_memory().unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();

    let source_ref = pack("telegram://pack/5");
    let source = cat.file_source_pack(sfw, &source_ref, "Source").unwrap();
    let curated = cat.create_local_pack("Curated").unwrap();

    let s = sticker("telegram://sticker/5");
    cat.add_sticker(source, &s).unwrap();
    cat.add_sticker(curated, &s).unwrap();

    // Same ref in two packs is two independent rows.
    cat.set_sticker_hidden(source, &s, true).unwrap();
    assert!(cat.sticker_hidden(source, &s).unwrap());
    assert_eq!(
        cat.list_stickers(curated)
            .unwrap()
            .iter()
            .filter(|e| !e.hidden)
            .count(),
        1
    );

    // Hiding a sticker that is not in the source pack is rejected.
    let err = cat
        .set_sticker_hidden(source, &sticker("telegram://sticker/99"), true)
        .unwrap_err();
    assert!(matches!(err, Error::StickerNotFound { .. }));

    // Adding a sticker to an unknown pack is rejected.
    let ghost = CollectionId::from_raw(999_999);
    assert!(matches!(
        cat.add_sticker(ghost, &s).unwrap_err(),
        Error::CollectionNotFound(_)
    ));

    // Deleting the remote source pack cannot remove the curated pack's entry.
    cat.delete_pack(source).unwrap();
    let curated_after = cat.list_stickers(curated).unwrap();
    assert_eq!(curated_after.len(), 1);
    assert_eq!(curated_after[0].sticker.as_str(), "telegram://sticker/5");
    assert!(!curated_after[0].hidden);
}

// ---------------------------------------------- AUTOINCREMENT id stability

#[test]
fn auto_increment_ids_do_not_alias_after_delete() {
    let cat = Catalog::open_in_memory().unwrap();

    // A deleted folder's id is never reused, so a stale id cannot alias a new row.
    let gif = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    cat.delete_folder(gif).unwrap();
    let replacement = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    assert_ne!(replacement, gif);
    assert!(replacement.as_i64() > gif.as_i64());
    assert!(matches!(
        cat.folder(gif).unwrap_err(),
        Error::FolderNotFound(_)
    ));
    assert!(matches!(
        cat.rename_folder(gif, "renamed").unwrap_err(),
        Error::FolderNotFound(_)
    ));
    assert_eq!(cat.folder(replacement).unwrap().name, "Memes");

    // The same guarantee applies to collections (packs).
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let src = cat
        .file_source_pack(sfw, &pack("telegram://pack/1"), "P")
        .unwrap();
    cat.delete_pack(src).unwrap();
    let src2 = cat
        .file_source_pack(sfw, &pack("telegram://pack/2"), "P2")
        .unwrap();
    assert_ne!(src2, src);
    assert!(src2.as_i64() > src.as_i64());
    assert!(matches!(
        cat.collection(src).unwrap_err(),
        Error::CollectionNotFound(_)
    ));
    assert_eq!(cat.collection(src2).unwrap().name, "P2");
}

// ----------------------------------------------------- dense list positions

#[test]
fn list_stickers_positions_are_dense_after_remove() {
    let cat = Catalog::open_in_memory().unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let pack_id = cat
        .file_source_pack(sfw, &pack("telegram://pack/1"), "P")
        .unwrap();

    let s1 = sticker("telegram://sticker/1");
    let s2 = sticker("telegram://sticker/2");
    cat.add_sticker(pack_id, &s1).unwrap();
    cat.add_sticker(pack_id, &s2).unwrap();

    // Removing the first of two leaves a hole in the internal position column,
    // but the returned positions must still be dense zero-based indices.
    cat.remove_sticker(pack_id, &s1).unwrap();
    let remaining = cat.list_stickers(pack_id).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].sticker.as_str(), "telegram://sticker/2");
    assert_eq!(remaining[0].position, 0);
}

// --------------------------------------------------------------- NUL in refs

#[test]
fn refs_reject_embedded_nul() {
    assert!(matches!(
        AnimationRef::new("a\0b").unwrap_err(),
        Error::InvalidRef
    ));
    assert!(matches!(
        PackRef::new("a\0b").unwrap_err(),
        Error::InvalidRef
    ));
    assert!(matches!(
        StickerRef::new("a\0b").unwrap_err(),
        Error::InvalidRef
    ));
}

// ----------------------------------------------------- usize::MAX clamping

#[test]
fn insert_sticker_at_clamps_usize_max() {
    let cat = Catalog::open_in_memory().unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let pack_id = cat
        .file_source_pack(sfw, &pack("telegram://pack/1"), "P")
        .unwrap();

    cat.add_sticker(pack_id, &sticker("telegram://sticker/0"))
        .unwrap();
    cat.add_sticker(pack_id, &sticker("telegram://sticker/1"))
        .unwrap();

    // usize::MAX is far beyond any real index; it must append at the end, not
    // overflow to a negative position (which would reorder the list).
    cat.insert_sticker_at(pack_id, &sticker("telegram://sticker/2"), usize::MAX)
        .unwrap();

    let entries = cat.list_stickers(pack_id).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| e.sticker.as_str())
            .collect::<Vec<_>>(),
        vec![
            "telegram://sticker/0",
            "telegram://sticker/1",
            "telegram://sticker/2"
        ]
    );
    assert_eq!(
        entries.iter().map(|e| e.position).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

// ------------------------------------------------------------ concurrency

#[test]
fn concurrent_moves_cannot_make_a_cycle() {
    let path = temp_db("concurrent_moves");
    let first = Catalog::open(&path).unwrap();
    let second = Catalog::open(&path).unwrap();
    let a = first.create_folder(FolderKind::Gif, "A", None).unwrap();
    let b = first.create_folder(FolderKind::Gif, "B", None).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let move_folder = |catalog: Catalog, folder, parent| {
        let barrier = barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            catalog.move_folder(folder, Some(parent))
        })
    };
    let a_under_b = move_folder(first, a, b);
    let b_under_a = move_folder(second, b, a);
    let results = [a_under_b.join().unwrap(), b_under_a.join().unwrap()];
    assert!(matches!(
        results,
        [Ok(()), Err(Error::FolderCycle { .. })] | [Err(Error::FolderCycle { .. }), Ok(())]
    ));

    std::fs::remove_file(&path).unwrap();
}

#[test]
fn concurrent_fresh_open_migrates_once() {
    let path = temp_db("concurrent_open");
    let path_writer = path.clone();
    let path_reader = path.clone();

    let writer = thread::spawn(move || Catalog::open(&path_writer));
    let reader = thread::spawn(move || Catalog::open(&path_reader));

    let cat_a = writer.join().unwrap().unwrap();
    let cat_b = reader.join().unwrap().unwrap();

    // Both connections must have the same usable schema after a single migration.
    let f1 = cat_a.create_folder(FolderKind::Gif, "A", None).unwrap();
    let f2 = cat_b.create_folder(FolderKind::Gif, "B", None).unwrap();
    assert_ne!(f1, f2);

    cat_a.close().unwrap();
    cat_b.close().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn concurrent_append_does_not_lose_stickers() {
    let path = temp_db("concurrent_append");
    let pack_raw = {
        let setup = Catalog::open(&path).unwrap();
        let sfw = setup
            .create_folder(FolderKind::Sticker, "SFW", None)
            .unwrap();
        setup
            .file_source_pack(sfw, &pack("telegram://pack/1"), "P")
            .unwrap()
            .as_i64()
    };

    let n: usize = 40;
    let mut handles = Vec::new();
    for (thread_idx, cat) in [
        (0usize, Catalog::open(&path).unwrap()),
        (1, Catalog::open(&path).unwrap()),
    ] {
        handles.push(thread::spawn(move || {
            let pack_id = CollectionId::from_raw(pack_raw);
            for i in (thread_idx..n).step_by(2) {
                let s = sticker(&format!("telegram://sticker/{i}"));
                cat.add_sticker(pack_id, &s).unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let cat = Catalog::open(&path).unwrap();
    let entries = cat.list_stickers(CollectionId::from_raw(pack_raw)).unwrap();
    let present: HashSet<String> = entries
        .iter()
        .map(|e| e.sticker.as_str().to_owned())
        .collect();
    assert_eq!(entries.len(), n);
    for i in 0..n {
        assert!(
            present.contains(&format!("telegram://sticker/{i}")),
            "missing sticker {i}"
        );
    }
    cat.close().unwrap();

    // The public list returns dense indices even if storage contains duplicates.
    // Verify the persisted positions directly so a non-atomic append fails here.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let distinct: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT position) FROM stickers WHERE collection_id = ?1",
            [pack_raw],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(usize::try_from(distinct).unwrap(), n);
    drop(conn);

    let _ = std::fs::remove_file(&path);
}

// ------------------------------------------------ root / direct membership

/// The exact v1 schema (no v2 tables), used to prove a real v1 -> v2 migration.
const V1_SCHEMA: &str = r#"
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
    CHECK ( (kind = 'source' AND ref_key IS NOT NULL) OR (kind = 'local' AND ref_key IS NULL) )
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
"#;

#[test]
fn migrates_v1_catalog_without_data_loss() {
    let path = temp_db("migrate_v1_to_v2");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(V1_SCHEMA).unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();

        conn.execute(
            "INSERT INTO folders (kind, name) VALUES ('gif', 'Memes')",
            [],
        )
        .unwrap();
        let gif_folder = conn.last_insert_rowid();
        conn.execute("INSERT INTO gifs (ref_key) VALUES ('demo://gif/old')", [])
            .unwrap();
        let gif_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO folder_gifs (folder_id, gif_id) VALUES (?1, ?2)",
            rusqlite::params![gif_folder, gif_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO collections (kind, ref_key, name) VALUES ('source', 'demo://pack/old', 'Old Pack')",
            [],
        )
        .unwrap();
        let pack_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stickers (collection_id, ref_key, position, hidden) VALUES (?1, 'demo://sticker/old', 0, 1)",
            rusqlite::params![pack_id],
        )
        .unwrap();
        drop(conn);
    }

    {
        let cat = Catalog::open(&path).unwrap();
        // Existing v1 data is intact after the migration.
        let roots = cat.list_root_folders(FolderKind::Gif).unwrap();
        assert_eq!(roots.len(), 1);
        let folder = roots[0].id;
        assert_eq!(
            cat.gifs_in_folder(folder).unwrap(),
            vec![AnimationRef::new("demo://gif/old").unwrap()]
        );
        let packs = cat.list_packs().unwrap();
        assert_eq!(packs.len(), 1);
        let stickers = cat.list_stickers(packs[0].id).unwrap();
        assert_eq!(stickers.len(), 1);
        assert_eq!(stickers[0].sticker.as_str(), "demo://sticker/old");
        assert!(stickers[0].hidden);
        assert!(cat.gifs_in_root().unwrap().is_empty());
        assert!(cat.stickers_in_root().unwrap().is_empty());

        // v2 APIs are now available and functional.
        cat.save_gif(&AnimationRef::new("demo://gif/new").unwrap())
            .unwrap();
        cat.save_sticker(&StickerRef::new("demo://sticker/new").unwrap())
            .unwrap();
        assert_eq!(cat.gifs_in_root().unwrap().len(), 1);
        assert_eq!(cat.stickers_in_root().unwrap().len(), 1);
    }

    let _ = std::fs::remove_file(&path);
}

#[test]
fn root_and_folder_membership_is_idempotent() {
    let cat = Catalog::open_in_memory().unwrap();
    let gif = AnimationRef::new("demo://gif/idem").unwrap();
    cat.save_gif(&gif).unwrap();
    cat.save_gif(&gif).unwrap();
    assert_eq!(cat.gifs_in_root().unwrap().len(), 1);

    let st = StickerRef::new("demo://sticker/idem").unwrap();
    cat.save_sticker(&st).unwrap();
    cat.save_sticker(&st).unwrap();
    assert_eq!(cat.stickers_in_root().unwrap().len(), 1);

    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    cat.file_sticker_to_folder(sfw, &st).unwrap();
    cat.file_sticker_to_folder(sfw, &st).unwrap();
    assert_eq!(cat.stickers_in_folder(sfw).unwrap().len(), 1);
}

#[test]
fn removal_is_scoped_to_just_that_location() {
    let cat = Catalog::open_in_memory().unwrap();
    let gif = AnimationRef::new("demo://gif/scope").unwrap();
    let memes = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    cat.save_gif(&gif).unwrap();
    cat.file_gif(memes, &gif).unwrap();
    cat.remove_gif_from_root(&gif).unwrap();
    assert_eq!(cat.gifs_in_root().unwrap().len(), 0);
    assert_eq!(cat.gifs_in_folder(memes).unwrap(), vec![gif.clone()]);

    let st = StickerRef::new("demo://sticker/scope").unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    let memes_sb = cat
        .create_folder(FolderKind::Sticker, "Memes Sticker", None)
        .unwrap();
    cat.save_sticker(&st).unwrap();
    cat.file_sticker_to_folder(sfw, &st).unwrap();
    cat.file_sticker_to_folder(memes_sb, &st).unwrap();
    cat.unfile_sticker_from_folder(sfw, &st).unwrap();
    assert_eq!(cat.stickers_in_folder(sfw).unwrap().len(), 0);
    assert_eq!(cat.stickers_in_folder(memes_sb).unwrap(), vec![st.clone()]);
    assert_eq!(cat.stickers_in_root().unwrap().len(), 1);
}

#[test]
fn direct_membership_rejects_wrong_kind_without_writes() {
    let cat = Catalog::open_in_memory().unwrap();
    let st = StickerRef::new("demo://sticker/wrong").unwrap();
    let gif_folder = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();

    let err = cat.file_sticker_to_folder(gif_folder, &st).unwrap_err();
    assert!(matches!(
        err,
        Error::FolderKindMismatch {
            expected: FolderKind::Sticker,
            got: FolderKind::Gif
        }
    ));
    // no folder_stickers row was written
    assert_eq!(cat.stickers_in_folder(sfw).unwrap(), Vec::new());
}

#[test]
fn root_and_direct_folder_membership_persist_across_reopen() {
    let path = temp_db("root_membership_reopen");
    let sticker = StickerRef::new("demo://sticker/persist").unwrap();
    let folder;
    {
        let cat = Catalog::open(&path).unwrap();
        cat.save_gif(&AnimationRef::new("demo://gif/persist").unwrap())
            .unwrap();
        folder = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
        cat.save_sticker(&sticker).unwrap();
        cat.file_sticker_to_folder(folder, &sticker).unwrap();
        cat.close().unwrap();
    }
    {
        let cat = Catalog::open(&path).unwrap();
        assert!(
            cat.gifs_in_root()
                .unwrap()
                .iter()
                .any(|a| a.as_str() == "demo://gif/persist")
        );
        assert_eq!(cat.stickers_in_root().unwrap(), vec![sticker.clone()]);
        assert_eq!(cat.stickers_in_folder(folder).unwrap(), vec![sticker]);
        assert!(cat.list_packs().unwrap().is_empty());
    }
    let _ = std::fs::remove_file(&path);
}

// ------------------------------------------------ catalog-wide pack listing

#[test]
fn list_packs_lists_unfiled_packs_and_survives_reopen() {
    let path = temp_db("list_packs_reopen");
    {
        let cat = Catalog::open(&path).unwrap();
        // Unfiled curated pack: created but never attached to any folder.
        cat.create_local_pack("Unfiled").unwrap();
        // A filed source pack, so the listing is not just curated packs.
        let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
        cat.file_source_pack(sfw, &pack("telegram://pack/list_alpha"), "Alpha")
            .unwrap();
        cat.close().unwrap();
    }
    {
        let cat = Catalog::open(&path).unwrap();
        let packs = cat.list_packs().unwrap();
        let names: Vec<&str> = packs.iter().map(|c| c.name.as_str()).collect();
        // The unfiled curated pack is catalog-wide visible even without a folder.
        assert!(names.contains(&"Unfiled"));
        assert!(names.contains(&"Alpha"));
        // Ordering is by name, then id, deterministically.
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }
    let _ = std::fs::remove_file(&path);
}

// ------------------------------------------------------ telegram provenance

/// The exact v2-only additions (on top of `V1_SCHEMA`), used to prove a real
/// v2 -> v3 migration preserves existing data.
const V2_SCHEMA: &str = r#"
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
CREATE TRIGGER trg_folder_stickers_kind
BEFORE INSERT ON folder_stickers
FOR EACH ROW
WHEN (SELECT kind FROM folders WHERE id = NEW.folder_id) <> 'sticker'
BEGIN
    SELECT RAISE(ABORT, 'sticker in non-sticker folder');
END;
"#;

#[test]
fn telegram_source_rejects_zero_and_out_of_range() {
    // Zero chat, zero/negative message, out-of-int53 range are all rejected.
    assert!(matches!(
        TelegramMessageSource::new(0, 1).unwrap_err(),
        Error::InvalidTelegramSource { .. }
    ));
    assert!(matches!(
        TelegramMessageSource::new(5, 0).unwrap_err(),
        Error::InvalidTelegramSource { .. }
    ));
    assert!(matches!(
        TelegramMessageSource::new(5, -3).unwrap_err(),
        Error::InvalidTelegramSource { .. }
    ));
    assert!(matches!(
        TelegramMessageSource::new(9_007_199_254_740_992, 1).unwrap_err(),
        Error::InvalidTelegramSource { .. }
    ));

    // Negative chat and the int53 max are allowed.
    assert_eq!(TelegramMessageSource::new(-100, 1).unwrap().chat_id, -100);
    assert!(TelegramMessageSource::new(9_007_199_254_740_991, 9_007_199_254_740_991,).is_ok());
}

#[test]
fn save_rejects_invalid_source_before_any_write() {
    let path = temp_db("tg_invalid_source");
    let gif = anim("telegram://animation/invalid");
    {
        let cat = Catalog::open(&path).unwrap();
        // A caller can build an invalid source via the public fields; the save
        // method must reject it without writing anything.
        let bad = TelegramMessageSource {
            chat_id: 0,
            message_id: 1,
        };
        let err = cat.save_telegram_gif(None, &gif, bad).unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidTelegramSource {
                chat_id: 0,
                message_id: 1
            }
        ));
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM gifs"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM tg_sources"), 0);
        drop(conn);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_telegram_gif_and_sticker_record_provenance() {
    let cat = Catalog::open_in_memory().unwrap();
    let gif = anim("telegram://animation/1");
    let st = sticker("telegram://sticker/1");

    let memes = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
    cat.save_telegram_gif(None, &gif, tg(10, 5)).unwrap();
    cat.save_telegram_gif(Some(memes), &gif, tg(20, 6)).unwrap();
    assert_eq!(
        cat.telegram_sources_for_gif(&gif).unwrap(),
        vec![tg(10, 5), tg(20, 6)]
    );

    let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
    cat.save_telegram_sticker(None, &st, tg(-1, 7)).unwrap();
    cat.save_telegram_sticker(Some(sfw), &st, tg(30, 8))
        .unwrap();
    assert_eq!(
        cat.telegram_sources_for_sticker(&st).unwrap(),
        vec![tg(-1, 7), tg(30, 8)]
    );

    // The membership created by these saves is visible to the existing read views.
    assert!(
        cat.gifs_in_root()
            .unwrap()
            .iter()
            .any(|a| a.as_str() == "telegram://animation/1")
    );
    assert_eq!(cat.gifs_in_folder(memes).unwrap(), vec![gif.clone()]);
    assert!(
        cat.stickers_in_root()
            .unwrap()
            .iter()
            .any(|s| s.as_str() == "telegram://sticker/1")
    );
    assert_eq!(cat.stickers_in_folder(sfw).unwrap(), vec![st.clone()]);
}

#[test]
fn telegram_source_pair_is_idempotent() {
    let cat = Catalog::open_in_memory().unwrap();
    let gif = anim("telegram://animation/idem");
    cat.save_telegram_gif(None, &gif, tg(5, 1)).unwrap();
    cat.save_telegram_gif(None, &gif, tg(5, 1)).unwrap();
    assert_eq!(cat.telegram_sources_for_gif(&gif).unwrap(), vec![tg(5, 1)]);

    let st = sticker("telegram://sticker/idem");
    cat.save_telegram_sticker(None, &st, tg(6, 2)).unwrap();
    cat.save_telegram_sticker(None, &st, tg(6, 2)).unwrap();
    assert_eq!(
        cat.telegram_sources_for_sticker(&st).unwrap(),
        vec![tg(6, 2)]
    );
}

#[test]
fn telegram_sources_are_bounded_and_deterministic() {
    let cat = Catalog::open_in_memory().unwrap();
    let gif = anim("telegram://animation/bounded");
    for i in 1..=40i64 {
        cat.save_telegram_gif(None, &gif, tg(i, 1)).unwrap();
    }
    let sources = cat.telegram_sources_for_gif(&gif).unwrap();
    // The bounded read never returns more than 32.
    assert_eq!(sources.len(), 32);
    // Deterministic: ascending chat id, then message id.
    let chat_ids: Vec<i64> = sources.iter().map(|s| s.chat_id).collect();
    let expected: Vec<i64> = (1..=32).collect();
    assert_eq!(chat_ids, expected);
}

#[test]
fn telegram_save_to_wrong_kind_rolls_back_without_writes() {
    let path = temp_db("tg_rollback");
    let source = tg(5, 10);
    let gif = anim("telegram://animation/rollback");
    let st = sticker("telegram://sticker/rollback");
    {
        let cat = Catalog::open(&path).unwrap();
        let sfw = cat.create_folder(FolderKind::Sticker, "SFW", None).unwrap();
        let memes = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();

        let err = cat.save_telegram_gif(Some(sfw), &gif, source).unwrap_err();
        assert!(matches!(
            err,
            Error::FolderKindMismatch {
                expected: FolderKind::Gif,
                got: FolderKind::Sticker
            }
        ));
        let err = cat
            .save_telegram_sticker(Some(memes), &st, source)
            .unwrap_err();
        assert!(matches!(
            err,
            Error::FolderKindMismatch {
                expected: FolderKind::Sticker,
                got: FolderKind::Gif
            }
        ));
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        // Neither the entity, the provenance, nor the membership were written.
        assert_eq!(count("SELECT COUNT(*) FROM gifs"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM tg_sources"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM gif_sources"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM folder_gifs"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM sticker_refs"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM sticker_sources"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM folder_stickers"), 0);
        drop(conn);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn move_sticker_rolls_back_when_a_reposition_write_fails() {
    let path = temp_db("sticker_move_rollback");
    let a = sticker("telegram://sticker/a");
    let b = sticker("telegram://sticker/b");
    let c = sticker("telegram://sticker/c");
    {
        let cat = Catalog::open(&path).unwrap();
        let folder = cat
            .create_folder(FolderKind::Sticker, "Curated", None)
            .unwrap();
        let pack = cat.file_local_pack(folder, "Pack").unwrap();
        for s in [&a, &b, &c] {
            cat.add_sticker(pack, s).unwrap();
        }

        // Force the *third* position rewrite (the `c` row) to abort. The whole move must
        // roll back, leaving the original order intact rather than a partially renumbered
        // collection (which the old remove+insert two-step could have left behind).
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER trg_sticker_move_fail
                 BEFORE UPDATE ON stickers
                 FOR EACH ROW
                 WHEN NEW.ref_key = 'telegram://sticker/c'
                 BEGIN
                     SELECT RAISE(ABORT, 'move aborted');
                 END;",
            )
            .unwrap();
        }

        // Moving "a" down one slot rewrites b, then a, then c; the `c` write aborts.
        let err = cat.move_sticker(pack, &a, 1).unwrap_err();
        assert!(
            err.to_string().contains("move aborted"),
            "expected the trigger to abort the move, got: {err}"
        );

        // The order must be unchanged and positions dense: the move was rolled back.
        let entries = cat.list_stickers(pack).unwrap();
        let order: Vec<&str> = entries.iter().map(|e| e.sticker.as_str()).collect();
        assert_eq!(
            order,
            [
                "telegram://sticker/a",
                "telegram://sticker/b",
                "telegram://sticker/c"
            ]
        );
        let positions: Vec<usize> = entries.iter().map(|e| e.position).collect();
        assert_eq!(positions, vec![0, 1, 2]);
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        // No partial or orphaned rows: the collection is exactly the original three, in order.
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM stickers WHERE ref_key IN ('telegram://sticker/a','telegram://sticker/b','telegram://sticker/c')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 3);
        drop(conn);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_to_missing_folder_errors_without_writes() {
    let path = temp_db("tg_missing_folder");
    let gif = anim("telegram://animation/ghost");
    {
        let cat = Catalog::open(&path).unwrap();
        let ghost = FolderId::from_raw(999_999);
        assert!(matches!(
            cat.save_telegram_gif(Some(ghost), &gif, tg(1, 2))
                .unwrap_err(),
            Error::FolderNotFound(_)
        ));
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM gifs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(conn);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn telegram_multi_source_survives_reopen_and_unfile() {
    let path = temp_db("tg_multi_source");
    let anim_ref = anim("telegram://animation/ms");
    let folder;
    {
        let cat = Catalog::open(&path).unwrap();
        folder = cat.create_folder(FolderKind::Gif, "Memes", None).unwrap();
        cat.save_telegram_gif(Some(folder), &anim_ref, tg(1, 100))
            .unwrap();
        cat.save_telegram_gif(None, &anim_ref, tg(-2, 200)).unwrap();
        // Dropping a folder membership must not lose the provenance of an item
        // that is still filed elsewhere (the root holds the -2 source).
        cat.unfile_gif(folder, &anim_ref).unwrap();
        assert_eq!(
            cat.telegram_sources_for_gif(&anim_ref).unwrap(),
            vec![tg(-2, 200), tg(1, 100)]
        );
        cat.close().unwrap();
    }
    {
        let cat = Catalog::open(&path).unwrap();
        assert_eq!(
            cat.telegram_sources_for_gif(&anim_ref).unwrap(),
            vec![tg(-2, 200), tg(1, 100)]
        );
        assert!(
            cat.gifs_in_root()
                .unwrap()
                .iter()
                .any(|a| a.as_str() == "telegram://animation/ms")
        );
        assert!(cat.gifs_in_folder(folder).unwrap().is_empty());
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn concurrent_sticker_saves_keep_both_resend_sources() {
    let path = temp_db("tg_concurrent_sticker");
    let catalog = Catalog::open(&path).unwrap();
    let folder = catalog
        .create_folder(FolderKind::Sticker, "Eevee", None)
        .unwrap();
    let sticker = StickerRef::new("telegram://sticker/shared").unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (location, source) in [(None, tg(5, 1)), (Some(folder), tg(-3, 2))] {
            let (path, start, sticker) = (&path, &start, &sticker);
            scope.spawn(move || {
                start.wait();
                let connection = Catalog::open(path).unwrap();
                connection
                    .save_telegram_sticker(location, sticker, source)
                    .unwrap();
            });
        }
    });
    assert_eq!(catalog.stickers_in_root().unwrap(), vec![sticker.clone()]);
    assert_eq!(
        catalog.stickers_in_folder(folder).unwrap(),
        vec![sticker.clone()]
    );
    assert_eq!(
        catalog.telegram_sources_for_sticker(&sticker).unwrap(),
        vec![tg(-3, 2), tg(5, 1)]
    );
    catalog.close().unwrap();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn migrates_v2_catalog_to_v3_preserving_data() {
    let path = temp_db("migrate_v2_to_v3");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(V1_SCHEMA).unwrap();
        conn.execute_batch(V2_SCHEMA).unwrap();
        conn.execute_batch("PRAGMA user_version = 2;").unwrap();

        conn.execute(
            "INSERT INTO folders (kind, name) VALUES ('gif','Memes')",
            [],
        )
        .unwrap();
        let folder_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO gifs (ref_key) VALUES ('telegram://animation/old')",
            [],
        )
        .unwrap();
        let gif_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO folder_gifs (folder_id, gif_id) VALUES (?1, ?2)",
            rusqlite::params![folder_id, gif_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gif_root_members (gif_id) VALUES (?1)",
            [gif_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sticker_refs (ref_key) VALUES ('telegram://sticker/old')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sticker_root_members (ref_key) VALUES ('telegram://sticker/old')",
            [],
        )
        .unwrap();
        drop(conn);
    }
    {
        let cat = Catalog::open(&path).unwrap();
        // Existing v2 memberships are intact after the v2 -> v3 migration.
        assert_eq!(
            cat.gifs_in_root().unwrap(),
            vec![AnimationRef::new("telegram://animation/old").unwrap()]
        );
        assert_eq!(
            cat.stickers_in_root().unwrap(),
            vec![StickerRef::new("telegram://sticker/old").unwrap()]
        );
        let memes = find_by_name(&cat.list_root_folders(FolderKind::Gif).unwrap(), "Memes");
        assert_eq!(
            cat.gifs_in_folder(memes).unwrap(),
            vec![AnimationRef::new("telegram://animation/old").unwrap()]
        );

        // The v3 provenance API is available and functional after migration.
        cat.save_telegram_gif(
            None,
            &AnimationRef::new("telegram://animation/new").unwrap(),
            tg(7, 99),
        )
        .unwrap();
        assert_eq!(
            cat.telegram_sources_for_gif(&AnimationRef::new("telegram://animation/new").unwrap())
                .unwrap(),
            vec![tg(7, 99)]
        );
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn rename_pack_updates_name_and_rejects_bad_input() {
    let cat = Catalog::open_in_memory().unwrap();
    let folder = cat
        .create_folder(FolderKind::Sticker, "Drawer", None)
        .unwrap();
    let pack = cat.file_local_pack(folder, "Old name").unwrap();
    assert_eq!(cat.collection(pack).unwrap().name, "Old name");

    // Empty name is rejected and the existing name is preserved.
    let err = cat.rename_pack(pack, "").unwrap_err();
    assert!(matches!(err, Error::EmptyName));
    assert_eq!(cat.collection(pack).unwrap().name, "Old name");

    // A real rename takes effect and is visible to list_packs.
    cat.rename_pack(pack, "New name").unwrap();
    assert_eq!(cat.collection(pack).unwrap().name, "New name");
    assert!(
        cat.list_packs()
            .unwrap()
            .iter()
            .any(|c| c.id == pack && c.name == "New name")
    );

    // Renaming an unknown pack is a CollectionNotFound, not a silent no-op.
    let ghost = CollectionId::from_raw(999_999);
    assert!(matches!(
        cat.rename_pack(ghost, "Ghost").unwrap_err(),
        Error::CollectionNotFound(_)
    ));
}
