CREATE TABLE IF NOT EXISTS question_forms (
    message_id TEXT PRIMARY KEY REFERENCES posts(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels(id),
    sequence INTEGER NOT NULL,
    launch_id TEXT NOT NULL,
    questions TEXT NOT NULL,
    fallback_start INTEGER NOT NULL,
    attention INTEGER NOT NULL CHECK(attention IN (0,1)),
    status TEXT NOT NULL CHECK(status IN ('open','dismissed','answered','withdrawn')),
    state TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    author_departed INTEGER NOT NULL DEFAULT 0 CHECK(author_departed IN (0,1))
) WITHOUT ROWID, STRICT;
CREATE INDEX IF NOT EXISTS open_question_forms
    ON question_forms(channel_id,sequence,attention) WHERE status='open';
CREATE INDEX IF NOT EXISTS answerable_question_launches
    ON question_forms(launch_id) WHERE author_departed=0 AND status IN ('open','dismissed');
-- A user post that answers a form. The answers themselves live in the form's state.
CREATE TABLE IF NOT EXISTS question_answers (
    message_id TEXT PRIMARY KEY REFERENCES posts(id) ON DELETE CASCADE,
    question_id TEXT NOT NULL UNIQUE REFERENCES question_forms(message_id) ON DELETE CASCADE
) WITHOUT ROWID, STRICT;
-- Receipts of committed submissions only; a form has at most two.
CREATE TABLE IF NOT EXISTS question_submissions (
    principal TEXT NOT NULL,
    request_key TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    wake_count INTEGER NOT NULL,
    PRIMARY KEY(principal,request_key)
) WITHOUT ROWID, STRICT;
-- Shares the sequence space of `changes`, whose kinds older stores constrain.
CREATE TABLE IF NOT EXISTS question_changes (
    channel_id TEXT NOT NULL REFERENCES channels(id),
    sequence INTEGER NOT NULL,
    message_id TEXT NOT NULL REFERENCES question_forms(message_id) ON DELETE CASCADE,
    PRIMARY KEY(channel_id,sequence)
) WITHOUT ROWID, STRICT;
