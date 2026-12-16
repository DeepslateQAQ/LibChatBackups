CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
    searchable_text,
    content='message',
    content_rowid='fts_rowid',
    tokenize='trigram'
  );

DROP TRIGGER IF EXISTS message_ai;

DROP TRIGGER IF EXISTS message_ad;

DROP TRIGGER IF EXISTS message_au;

CREATE TRIGGER message_ai AFTER INSERT ON message BEGIN
    UPDATE message SET
      fts_rowid = (SELECT COALESCE(MAX(fts_rowid), 0) + 1 FROM message),
      searchable_text = COALESCE((
  SELECT group_concat(text, ' ')
  FROM (
    SELECT json_extract(value, '$.text') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') = 'text'
      AND json_extract(value, '$.text') IS NOT NULL
      AND trim(json_extract(value, '$.text')) != ''

    UNION ALL

    SELECT json_extract(value, '$.data.content') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') IN ('data-code', 'data-translation', 'data-compact')
      AND json_extract(value, '$.data.content') IS NOT NULL
      AND trim(json_extract(value, '$.data.content')) != ''

    UNION ALL

    SELECT json_extract(value, '$.data.compactedContent') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') = 'data-compact'
      AND json_extract(value, '$.data.compactedContent') IS NOT NULL
      AND trim(json_extract(value, '$.data.compactedContent')) != ''

    UNION ALL

    SELECT json_extract(value, '$.data.message') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') = 'data-error'
      AND json_extract(value, '$.data.message') IS NOT NULL
      AND trim(json_extract(value, '$.data.message')) != ''

  )
), '')
    WHERE id = NEW.id;
    INSERT INTO message_fts(rowid, searchable_text)
    SELECT fts_rowid, searchable_text FROM message WHERE id = NEW.id;
  END;

CREATE TRIGGER message_ad AFTER DELETE ON message BEGIN
    INSERT INTO message_fts(message_fts, rowid, searchable_text)
    VALUES ('delete', OLD.fts_rowid, OLD.searchable_text);
  END;

CREATE TRIGGER message_au AFTER UPDATE OF data ON message BEGIN
    INSERT INTO message_fts(message_fts, rowid, searchable_text)
    VALUES ('delete', OLD.fts_rowid, OLD.searchable_text);
    UPDATE message SET searchable_text = COALESCE((
  SELECT group_concat(text, ' ')
  FROM (
    SELECT json_extract(value, '$.text') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') = 'text'
      AND json_extract(value, '$.text') IS NOT NULL
      AND trim(json_extract(value, '$.text')) != ''

    UNION ALL

    SELECT json_extract(value, '$.data.content') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') IN ('data-code', 'data-translation', 'data-compact')
      AND json_extract(value, '$.data.content') IS NOT NULL
      AND trim(json_extract(value, '$.data.content')) != ''

    UNION ALL

    SELECT json_extract(value, '$.data.compactedContent') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') = 'data-compact'
      AND json_extract(value, '$.data.compactedContent') IS NOT NULL
      AND trim(json_extract(value, '$.data.compactedContent')) != ''

    UNION ALL

    SELECT json_extract(value, '$.data.message') AS text
    FROM json_each(json_extract(NEW.data, '$.parts'))
    WHERE json_extract(value, '$.type') = 'data-error'
      AND json_extract(value, '$.data.message') IS NOT NULL
      AND trim(json_extract(value, '$.data.message')) != ''

  )
), '') WHERE id = NEW.id;
    INSERT INTO message_fts(rowid, searchable_text)
    SELECT fts_rowid, searchable_text FROM message WHERE id = NEW.id;
  END;

CREATE VIRTUAL TABLE IF NOT EXISTS agent_session_message_fts USING fts5(
    searchable_text,
    content='agent_session_message',
    content_rowid='fts_rowid',
    tokenize='trigram'
  );

DROP TRIGGER IF EXISTS agent_session_message_ai;

DROP TRIGGER IF EXISTS agent_session_message_ad;

DROP TRIGGER IF EXISTS agent_session_message_au;

CREATE TRIGGER agent_session_message_ai AFTER INSERT ON agent_session_message BEGIN
  UPDATE agent_session_message SET
    fts_rowid = (SELECT COALESCE(MAX(fts_rowid), 0) + 1 FROM agent_session_message)
  WHERE id = NEW.id;
  INSERT INTO agent_session_message_fts(rowid, searchable_text)
  SELECT fts_rowid, searchable_text FROM agent_session_message WHERE id = NEW.id;
END;

CREATE TRIGGER agent_session_message_ad AFTER DELETE ON agent_session_message BEGIN
    INSERT INTO agent_session_message_fts(agent_session_message_fts, rowid, searchable_text)
    VALUES ('delete', OLD.fts_rowid, OLD.searchable_text);
  END;

CREATE TRIGGER agent_session_message_au AFTER UPDATE OF searchable_text ON agent_session_message
    WHEN OLD.searchable_text IS NOT NEW.searchable_text BEGIN
    INSERT INTO agent_session_message_fts(agent_session_message_fts, rowid, searchable_text)
    VALUES ('delete', OLD.fts_rowid, OLD.searchable_text);
    INSERT INTO agent_session_message_fts(rowid, searchable_text) VALUES (NEW.fts_rowid, NEW.searchable_text);
  END;
