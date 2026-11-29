# Local organizer smoke test

The local desktop prototype is a catalog editor. It works with reference
strings, not media files or a Telegram account. The UI toolkit used here is
not a decision about the connected client.

## Demo workflow

Run `cargo run --locked --features desktop --bin fuzzygram -- --demo` in a
graphical session. Demo data is in memory and resets when the app exits.

1. Browse the GIF tree to `Memes/Pokémon/Pikachu` and `Office/Tableflip`.
   File the same animation in both folders. Remove it from the first and
   confirm it remains in the second.
2. Move a folder with children into another folder of the same kind, then
   move it back to the root. Its descendants and their memberships should
   stay intact. Moving it into itself or a descendant must not change the
   tree.
3. Open `SFW → Pokémon Pack`. Select **Show hidden stickers**, restore
   Pikachu, and hide it again. The curated `SFW → Eevee` pack should show
   its copy regardless of the source sticker's hidden state.
4. In `Memes → Gen 1`, choose `Eevee` as the curation destination and add
   Charmander. Open `Eevee` to check that the new entry appears without
   moving it out of `Gen 1`.

## Save from the sample chat

Use the sample chat, not a real Telegram conversation. Right-click
**GIF — party** and **Sticker — eevee** and save each one. Check that each
appears directly in the matching media drawer root, with no folder or pack
created. Repeat the save
and confirm the root still shows only one entry per item. Try the explicit
save action as an alternative to right-clicking.

Drag the sample GIF onto a nested GIF folder and the sticker onto a nested
sticker folder. Confirm each appears in the target without disappearing
from the chat or the drawer root. The sticker should appear as an individual
item, not as a new pack. Try dropping the GIF onto the sticker folder; neither
destination should change. Remove the sticker from its folder and verify the
root copy remains.

## Persistence workflow

Run `cargo run --locked --features desktop --bin fuzzygram -- --db organizer.sqlite`
with a fresh, writable path. Create a folder and a nested folder and file
a test GIF reference. Create a sticker source pack and a curated pack.
Add and hide a test source sticker. Close the app and reopen the same path.
Check that the folder tree, references, and hidden state survived. Use a
different path to verify that a separate catalog starts empty.
Repeat the sample-chat save actions in this catalog and restart again.
Verify that the drawer roots and the named folders still contain the
items you saved in each location.

Then remove a pack from its last folder and restart again. Verify that you
can still find it in the pack picker and attach it to a folder without
re-creating it or losing its stickers. Use fabricated reference strings in
these tests, not a Telegram session or real account credentials.

Run these smoke tests on Windows and Arch Linux (Wayland and X11 where
available). Record the OS, backend, and failures. Live media previews and
cross-client sending belong to the [connected prototype](connected-prototype.md).
