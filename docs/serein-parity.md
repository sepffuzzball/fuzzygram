# SereinGram parity inventory

The [pinned SereinGram matrix][matrix] contains 194 distinct `SG-*` rows in
18 families. That includes upstream work in progress and implementation details
specific to its C++ fork; it is a scope inventory, not 194 verified behaviors.
Keep the upstream ID when tracking the corresponding user-facing behavior in
Fuzzygram. Do not count an upstream implementation or a local mock as verified.

| Family | Upstream rows | Fuzzygram acceptance track |
| --- | ---: | --- |
| `PLAT` | 12 | Platform builds, packaging, updates and release checks |
| `BRAND` | 7 | Fuzzygram identity, app IDs, disclosures and notices |
| `CORE` | 13 | Settings, persistence, localization, configuration and quality checks |
| `GHOST` | 12 | Terms review; prohibited suppression is deferred, unrelated behaviors reviewed separately |
| `HIST` | 10 | Retention and access review; no bypass of self-destruct |
| `FILTER` | 12 | Local filtering, link rules and keyword alerts |
| `PRIV` | 13 | Local privacy and device tools; defer sponsor suppression, review protected content separately |
| `APPEAR` | 15 | Appearance, presentation, notifications and typography |
| `CHATS` | 18 | Chat list, folders, navigation, search and management |
| `MSG` | 15 | Message rendering, details, and related actions |
| `COMPOSE` | 13 | Composer, shortcuts, and send options |
| `MENU` | 11 | Menus and contextual actions |
| `MEDIA` | 14 | [Per-ID media checklist](media-parity.md) |
| `TRANS` | 11 | Translation and transcription; terms and consent review before integrations |
| `NET` | 9 | Network, proxy and diagnostics |
| `ACCT` | 2 | Account-related behavior |
| `ADMIN` | 4 | Group and channel administration |
| `TG` | 3 | Telegram baseline behaviors; map to the [desktop checklist](desktop-parity.md) |

For each ID selected for work, record the expected behavior and one of
**unverified**, **implemented**, **verified**, or **blocked**, with a reason
where applicable. A verification record needs a platform, test scenario, and
observable result against the reference client. Separate internal architecture
choices from externally observable behavior; Fuzzygram does not need SereinGram's
code-generation stack or branding to meet the same user needs.

[matrix]: https://github.com/eltavine/SereinGram/blob/f4c2cfe2af865c08f8f4e6e82d282ca0b65a3c12/docs/serein/features.md
