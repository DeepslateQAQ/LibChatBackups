"""Generate a synthetic Room archive with a committed WAL and an uncommitted tail."""

import json
import sqlite3
import tempfile
import zipfile
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOPIC = '1dbcfed4-711b-40d2-a1aa-aedcd4bc0350'


def generate(output: Path) -> None:
    schema = json.loads((ROOT / 'schemas/rikkahub/room_35.json').read_bytes())['database']
    with tempfile.TemporaryDirectory() as td:
        main = Path(td) / 'rikka_hub.db'
        wal = main.with_name('rikka_hub.db-wal')
        with closing(sqlite3.connect(main)) as db:
            db.execute('PRAGMA page_size=4096')
            db.execute('PRAGMA user_version=35')
            db.execute('PRAGMA journal_mode=WAL')
            db.execute('PRAGMA wal_autocheckpoint=0')
            for table in schema['entities']:
                for obj in [table, *table.get('indices', [])]:
                    db.execute(obj['createSql'].replace('${TABLE_NAME}', table['tableName']))
            for stmt in schema['setupQueries']:
                db.execute(stmt)
            db.commit()
            db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
            db.execute('INSERT INTO ConversationEntity(id,title,nodes,create_at,update_at) VALUES (?, ?, ?, 0, 0)',
                       (TOPIC, 'Wal topic', '[]'))
            message = {'id': '73249b7d-bf1b-4f27-b8c9-c948553b85f2', 'role': 'USER',
                       'parts': [{'type': 'text', 'text': 'WAL committed'}],
                       'createdAt': '2024-01-01T00:00:00'}
            db.execute('INSERT INTO message_node VALUES (?, ?, 0, ?, 0)',
                       ('67772f72-b53e-4a57-b334-d27835aab2cb', TOPIC, json.dumps([message])))
            db.commit()
            committed = wal.stat().st_size
            db.execute("UPDATE ConversationEntity SET title='Not committed'")
            db.execute("UPDATE message_node SET messages='[]'")
            db.commit()
            tail = wal.read_bytes()[:-(4096 + 24)]
            assert len(tail) > committed and len(tail[committed:]) % (4096 + 24) == 0
            image = main.read_bytes()
        main.write_bytes(image)
        with closing(sqlite3.connect(main.as_uri() + '?immutable=1', uri=True)) as db:
            assert db.execute('SELECT COUNT(*) FROM message_node').fetchone() == (0,)
        wal.write_bytes(tail)
        with closing(sqlite3.connect(main)) as db:
            assert db.execute('SELECT title FROM ConversationEntity').fetchall() == [('Wal topic',)]
            assert db.execute('SELECT messages FROM message_node').fetchall() == [(json.dumps([message]),)]
            assert db.execute('PRAGMA integrity_check').fetchall() == [('ok',)]
        with zipfile.ZipFile(output, 'w', compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr(main.name, image)
            archive.writestr(wal.name, tail)


if __name__ == '__main__':
    generate(ROOT / 'tests/fixtures/room35-wal.zip')
