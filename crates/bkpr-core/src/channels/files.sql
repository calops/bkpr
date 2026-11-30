-- Bulk originals never enter SQLite. Legacy PNGs retain their original BLOB until resolved.
CREATE TABLE IF NOT EXISTS channel_files (
    id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL REFERENCES channels(id),
    descriptor TEXT NOT NULL,
    byte_len INTEGER NOT NULL CHECK(byte_len BETWEEN 0 AND 1073741824),
    legacy_id TEXT UNIQUE REFERENCES attachments(id) ON DELETE CASCADE,
    principal TEXT,
    actor TEXT,
    transfer_key TEXT,
    spec_hash BLOB,
    expires_ms INTEGER,
    CHECK ((legacy_id IS NOT NULL AND legacy_id=id AND principal IS NULL AND actor IS NULL AND transfer_key IS NULL AND expires_ms IS NULL) OR
           (legacy_id IS NULL AND principal IS NOT NULL AND actor IS NOT NULL AND transfer_key IS NOT NULL AND length(spec_hash)=32)),
    UNIQUE(channel_id,principal,transfer_key)
) STRICT;
CREATE INDEX IF NOT EXISTS channel_file_expiry ON channel_files(expires_ms,id) WHERE expires_ms IS NOT NULL;
CREATE TABLE IF NOT EXISTS channel_file_budget (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    total_bytes INTEGER NOT NULL CHECK(total_bytes>=0),
    total_files INTEGER NOT NULL CHECK(total_files>=0),
    staged_bytes INTEGER NOT NULL CHECK(staged_bytes>=0),
    staged_files INTEGER NOT NULL CHECK(staged_files>=0)
) STRICT;
INSERT OR IGNORE INTO channel_file_budget
    SELECT 1,coalesce(sum(length(bytes)),0),count(*),0,0 FROM attachments;
CREATE TRIGGER IF NOT EXISTS channel_png_added AFTER INSERT ON attachments BEGIN
    UPDATE channel_file_budget SET total_bytes=total_bytes+length(NEW.bytes),total_files=total_files+1;
END;
CREATE TRIGGER IF NOT EXISTS channel_png_removed AFTER DELETE ON attachments BEGIN
    UPDATE channel_file_budget SET total_bytes=total_bytes-length(OLD.bytes),total_files=total_files-1;
END;
CREATE TABLE IF NOT EXISTS channel_file_unlinks(id TEXT PRIMARY KEY,display_name TEXT NOT NULL) WITHOUT ROWID, STRICT;
CREATE TRIGGER IF NOT EXISTS channel_file_added AFTER INSERT ON channel_files BEGIN
    UPDATE channel_file_budget SET total_bytes=total_bytes+NEW.byte_len,total_files=total_files+1,
        staged_bytes=staged_bytes+iif(NEW.expires_ms IS NULL,0,NEW.byte_len),staged_files=staged_files+(NEW.expires_ms IS NOT NULL);
END;
CREATE TRIGGER IF NOT EXISTS channel_file_posted AFTER UPDATE OF expires_ms ON channel_files WHEN OLD.expires_ms IS NOT NULL AND NEW.expires_ms IS NULL BEGIN
    UPDATE channel_file_budget SET staged_bytes=staged_bytes-NEW.byte_len,staged_files=staged_files-1;
END;
CREATE TRIGGER IF NOT EXISTS channel_file_removed AFTER DELETE ON channel_files BEGIN
    UPDATE channel_file_budget SET total_bytes=total_bytes-OLD.byte_len,total_files=total_files-1,
        staged_bytes=staged_bytes-iif(OLD.expires_ms IS NULL,0,OLD.byte_len),staged_files=staged_files-(OLD.expires_ms IS NOT NULL);
    INSERT INTO channel_file_unlinks VALUES(OLD.id,json_extract(OLD.descriptor,'$.file.display_name'));
END;
CREATE VIEW IF NOT EXISTS channel_attachment_descriptors AS
    SELECT id,channel_id,descriptor FROM channel_files
    UNION ALL SELECT a.id,a.channel_id,a.descriptor FROM attachments a
    WHERE NOT EXISTS(SELECT 1 FROM channel_files f WHERE f.id=a.id);
