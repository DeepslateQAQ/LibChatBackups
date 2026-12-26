# Vendored backup schema resources

These unmodified Room and Drift exports let the library create and validate
SQLite databases offline. The links below point to the schema directories
at the release commits. The local filenames retain the database version `N`.

| Release | Upstream commit | Local file | Versions |
| --- | --- | --- | --- |
| RikkaHub 3.1.0 | [`eeef60b22ba24383daf51f3c6c2e5b75bbab6bba`](https://github.com/rikkahub/rikkahub/tree/eeef60b22ba24383daf51f3c6c2e5b75bbab6bba/app/schemas/me.rerere.rikkahub.data.db.AppDatabase) | `rikkahub/room_<N>.json` | 24–31 |
| RikkaHub 3.4.0 | [`077924ae2cb4057fb8821e741bf5beb6970af5de`](https://github.com/rikkahub/rikkahub/tree/077924ae2cb4057fb8821e741bf5beb6970af5de/app/schemas/me.rerere.rikkahub.data.db.AppDatabase) | `rikkahub/room_<N>.json` | 32–35 |
| RikkaHub 3.4.1 | [`52656fa1ff48e21381214b8e43e760e5a53d446d`](https://github.com/rikkahub/rikkahub/tree/52656fa1ff48e21381214b8e43e760e5a53d446d/app/schemas/me.rerere.rikkahub.data.db.AppDatabase) | `rikkahub/room_<N>.json` | 24–35 |
| Kelivo v1.3.1 | [`4742d2e2861d963a65d8f642eeba9782566cd426`](https://github.com/Chevey339/kelivo/tree/4742d2e2861d963a65d8f642eeba9782566cd426/drift_schemas/app_database) | `kelivo/drift_<N>.json` | 1–3 |
| Kelivo v1.3.9 | [`c6ebb3942debe8c043b79cd4b8720d718d47d087`](https://github.com/Chevey339/kelivo/tree/c6ebb3942debe8c043b79cd4b8720d718d47d087/drift_schemas/app_database) | `kelivo/drift_<N>.json` | 5–9 |
| Kelivo v1.3.10 | [`04979dbdfaf252202356e3efa46a3cba47c83e2b`](https://github.com/Chevey339/kelivo/tree/04979dbdfaf252202356e3efa46a3cba47c83e2b/drift_schemas/app_database) | `kelivo/drift_<N>.json` | 5–9 |
| Cuplivo v4.3.0 | [`282dc0b08f5a5f4ea4d644b02c60cdac668a0860`](https://github.com/cuplivo/cuplivo/tree/282dc0b08f5a5f4ea4d644b02c60cdac668a0860/drift_schemas/app_database) | `kelivo/drift_<N>.json` | 1–3 |
| Cuplivo v5.1.0 | [`ccbfe6048059eda15ed7b6ac30fd6b2b198480e7`](https://github.com/cuplivo/cuplivo/tree/ccbfe6048059eda15ed7b6ac30fd6b2b198480e7/drift_schemas/app_database) | `cuplivo/drift_<N>.json` | 5–8 |
| Cuplivo v6.0.0 (prerelease) | [`d12dc87ea2ecdf569bc81198ad07a933d18075ac`](https://github.com/cuplivo/cuplivo/tree/d12dc87ea2ecdf569bc81198ad07a933d18075ac/drift_schemas/app_database) | `cuplivo/drift_<N>.json` | 5–8 |
| Cuplivo v6.1.0 (prerelease) | [`28f3ddf19331bc92aae1571ae4a5877b91172dd6`](https://github.com/cuplivo/cuplivo/tree/28f3ddf19331bc92aae1571ae4a5877b91172dd6/drift_schemas/app_database) | `cuplivo/drift_<N>.json` | 5–8 |
| Cuplivo v6.5.0 | [`de1499c214beaaec0ec4c851819d68a166e4f377`](https://github.com/cuplivo/cuplivo/tree/de1499c214beaaec0ec4c851819d68a166e4f377/drift_schemas/app_database) | `cuplivo/drift_<N>.json` | 5–9 |

## Choosing an export

RikkaHub publishes `<N>.json` under `app/schemas/me.rerere.rikkahub.data.db.AppDatabase/`.
Keep each Room export with its own identity hash. For Room 35 the value in
`room_master_table` at ID 42 is `37b2c7f9be2f1c2ee4bb9841212d328e`.

Kelivo and Cuplivo publish `drift_schemas/app_database/drift_schema_v<N>.json`.
Both skip version 4. The Drift 1–3 files are byte-identical across both
products. Cuplivo v6.5.0 retains the Drift 5–8 exports from v5.1.0, v6.0.0
and v6.1.0 and adds Drift 9. For versions 5–9 the SQLite definitions match
Kelivo's, but two
`UiBudgets` import URIs use `package:Cuplivo/` in place of `package:Kelivo/`.
We keep both originals so their file hashes match each release.

Use the archive metadata and application-specific records to identify the
producer when possible. A Drift version alone cannot distinguish the two
applications. [Kelivo v1.3.10](https://github.com/Chevey339/kelivo/blob/04979dbdfaf252202356e3efa46a3cba47c83e2b/lib/core/services/backup/data_sync.dart#L289-L308)
writes archive 3 with Drift 9. [Cuplivo v6.1.0](https://github.com/cuplivo/cuplivo/blob/28f3ddf19331bc92aae1571ae4a5877b91172dd6/lib/core/services/backup/backup_archive_format.dart#L10-L29)
writes archive 4 with Drift 8, as in v5.1.0 and v6.0.0.
[Cuplivo v6.5.0](https://github.com/cuplivo/cuplivo/blob/de1499c214beaaec0ec4c851819d68a166e4f377/lib/core/database/app_database.dart#L875-L879)
writes archive 4 with Drift 9.

## Licensing and updates

The three upstream projects publish their resources under the GNU Affero
General Public License, version 3. The original license texts accompany the
exports in [rikkahub/LICENSE](rikkahub/LICENSE) and [kelivo/LICENSE](kelivo/LICENSE).
[Cuplivo's license](https://github.com/cuplivo/cuplivo/blob/28f3ddf19331bc92aae1571ae4a5877b91172dd6/LICENSE)
is byte-identical to Kelivo's.

For a new release, compare each downloaded file with its Git blob at the
release commit. Add new snapshots without reformatting the JSON or replacing
historical files. Keep the original SQL and identity hashes intact.
